//! Process-global cache of the runner's OWN main-window `HWND`, so a detector
//! can name the window it wants to probe without ever touching the Tauri event
//! loop.
//!
//! Plan `2026-08-19-runner-blocked-ui-thread-cannot-be-closed`, Phase 4 step 1.
//!
//! # Why this module exists at all
//!
//! `tauri::Window::hwnd()` looks like a cheap accessor and is not one. It is an
//! **unbounded event-loop getter**: `tauri-2.12.5/src/window/mod.rs:1765` →
//! `WindowDispatch::window_handle` (`tauri-runtime-wry-2.12.3/src/lib.rs:2000-2006`)
//! → `get_raw_window_handle` (`:1837-1841`) → `window_getter!` (`:205-210`) →
//! `getter!` (`:196-203`), whose last act is `rx.recv()`
//! **with no timeout**. Calling it from a native-hang detector parks the
//! detector on precisely the thread it was written to observe — the detector
//! then shares fate with its subject and reports nothing, forever.
//!
//! Calling it **once, at startup, on the UI thread** is safe: `send_user_message`
//! short-circuits to a direct inline call when it is already on the main thread
//! (`tauri-runtime-wry-2.12.3/src/lib.rs:263-280`), so there is no channel and
//! no `recv()`. That is the only place [`set_main_hwnd`] should be called from.
//!
//! # Crate choice is load-bearing
//!
//! Three `windows`-family crates are in this build at three versions
//! (`windows-sys 0.59`, `windows 0.58`, and `windows 0.62` renamed to
//! `windows-capture`), and `HWND` is a *distinct type* in each. This module
//! stays entirely inside **`windows-sys 0.59`** and hands out a plain `isize`,
//! so a consumer can cast to whichever `HWND` its own call site needs without
//! this module having an opinion. `isize` is also `Send`, which the raw
//! `*mut c_void` `HWND` is not — that is what lets the handle live in a
//! process-global atomic readable from a monitor thread.

/// The cached main-window handle, as a raw `isize`.
///
/// `0` is the sentinel for "not resolved yet" — a real `HWND` is never null.
/// An atomic (rather than a `OnceLock`) because the fallback resolver may fill
/// it in later, from a different thread, without the startup path having run.
#[cfg(windows)]
static MAIN_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Warn once — not on every 5 s tick — the first time the cache is found stale.
#[cfg(windows)]
static STALE_CACHE_LOGGED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Record the main window's `HWND`.
///
/// **Call this exactly once, from the UI thread, right after the main window is
/// built** — never from a detector (see the module docs). A zero value is
/// ignored: it is the "unresolved" sentinel, so caching it would be
/// indistinguishable from never having run.
#[cfg(windows)]
pub fn set_main_hwnd(hwnd: isize) {
    if hwnd == 0 {
        tracing::warn!("ui_thread_probe: refusing to cache a null main-window HWND");
        return;
    }
    MAIN_HWND.store(hwnd, std::sync::atomic::Ordering::SeqCst);
    let tid = publish_ui_thread_of(hwnd);
    tracing::info!("ui_thread_probe: cached main-window HWND {hwnd:#x} (UI thread id {tid})");
}

/// Publish the OS thread id that owns `hwnd` — the native UI thread — so a
/// `wedge_diagnostics` record can name THAT thread's wait reason rather than
/// only an anonymous histogram (plan
/// `2026-11-04-runner-wedge-detector-reads-a-boot-as-a-wedge-and-never-bound-is-silent`,
/// Phase 1). Returns the id, `0` when the handle names no window.
///
/// `GetWindowThreadProcessId` is a message-free window-table read (the same
/// call the sweep below relies on), so it is safe on every path that caches a
/// handle, including the fallback one a detector reaches.
#[cfg(windows)]
fn publish_ui_thread_of(hwnd: isize) -> u32 {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    // SAFETY: read-only window-table query; a stale handle yields 0. The pid
    // out-parameter is optional and passed as null.
    let tid = unsafe { GetWindowThreadProcessId(hwnd as HWND, std::ptr::null_mut()) };
    qontinui_runner_lib::wedge_diagnostics::set_ui_thread_os_id(tid);
    tid
}

/// Forget the cached handle, so the next [`main_hwnd`] re-resolves from
/// scratch.
///
/// **Call this from any path that destroys the main window** — today the one
/// caller is `webview_recovery::recreate_main_window`, which does
/// `existing.destroy()` and rebuilds. Without it the memo would keep handing
/// out the handle of a window that no longer exists.
///
/// This is belt-and-braces, not the only defence: [`main_hwnd`] validates the
/// cache with `IsWindow` on every read, so a missed invalidation costs one
/// extra `EnumWindows` sweep rather than permanently disabling detection. Both
/// exist because the failure mode is silent and terminal — a stale memo made
/// the Phase 4 probe report UNKNOWN for the **rest of the process's life**,
/// and UNKNOWN is deliberately never escalated.
#[cfg(windows)]
pub fn invalidate_main_hwnd() {
    let previous = MAIN_HWND.swap(0, std::sync::atomic::Ordering::SeqCst);
    if previous != 0 {
        tracing::info!(
            "ui_thread_probe: invalidated cached main-window HWND {previous:#x} \
             (window destroyed) — the next probe will re-resolve"
        );
    }
    // A fresh window is a fresh reason to be told about staleness.
    STALE_CACHE_LOGGED.store(false, std::sync::atomic::Ordering::SeqCst);
}

/// The main window's `HWND` as a raw `isize`, or `None` if it cannot be
/// established.
///
/// Resolution order:
/// 1. the value cached by [`set_main_hwnd`] at startup, **validated with
///    `IsWindow`** (the normal path);
/// 2. an `EnumWindows` + `GetWindowThreadProcessId` sweep over **this process's
///    own** top-level windows, for the case where the startup cache did not run
///    or no longer names a live window (headless/server mode, a window rebuilt
///    by webview recovery, a detector that starts before window construction).
///    A successful sweep is memoized into the same slot so the 5 s-cadence
///    caller does not re-enumerate.
///
/// Never touches the Tauri event loop on either path.
///
/// # Why the cache is validated rather than trusted
///
/// `set_main_hwnd` is called exactly once, from `main.rs`'s window-construction
/// arm. `webview_recovery::recreate_main_window` then `destroy()`s that window
/// and builds a new one — after which the memo names a dead handle,
/// `SendMessageTimeoutW` fails with `ERROR_INVALID_WINDOW_HANDLE`, and the
/// Phase 4 probe reports UNKNOWN. UNKNOWN is (correctly) never escalated, so
/// without this validation **one webview recovery turns native-hang detection
/// off for the remaining lifetime of the process** — the exact class of silent,
/// permanent blindness this whole plan exists to remove.
///
/// `IsWindow` is cheap and non-blocking (it inspects the window table; it does
/// not message the owning thread), so it is safe to call from the detector at
/// its 5 s cadence and cannot inherit the hang. Its one documented weakness —
/// a recycled handle value can make a dead handle look live — is covered by the
/// sweep's own-PID filter on the re-resolve path, and is in any case a strictly
/// better failure than the unconditional staleness it replaces.
///
/// `allow(dead_code)`: the periodic reader is the native-message-loop liveness
/// rung in `health_monitor`; the HTTP reader is the close-door verdict in
/// `mcp/ui_bridge/page.rs`. Both are `cfg`-independent callers, so this stays
/// annotated for builds that compile neither.
#[allow(dead_code)]
#[cfg(windows)]
pub fn main_hwnd() -> Option<isize> {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::IsWindow;

    let cached = MAIN_HWND.load(std::sync::atomic::Ordering::SeqCst);
    if cached != 0 {
        // SAFETY: a read-only query against the OS window table. A stale or
        // bogus handle is exactly what this call is for — it answers `FALSE`
        // rather than faulting.
        if unsafe { IsWindow(cached as HWND) } != 0 {
            return Some(cached);
        }
        // Stale: the window was destroyed (a `webview_recovery` recreate, most
        // likely) without anyone invalidating the memo. Drop it and re-resolve.
        MAIN_HWND.store(0, std::sync::atomic::Ordering::SeqCst);
        if !STALE_CACHE_LOGGED.swap(true, std::sync::atomic::Ordering::SeqCst) {
            tracing::warn!(
                "ui_thread_probe: cached main-window HWND {cached:#x} no longer names a live \
                 window — re-resolving via EnumWindows"
            );
        }
    }
    let found = resolve_own_main_window()?;
    // Memoize the fallback so a periodic caller pays the sweep once. Racing
    // writers necessarily agree (same process, same window), so a plain store
    // is fine.
    MAIN_HWND.store(found, std::sync::atomic::Ordering::SeqCst);
    publish_ui_thread_of(found);
    STALE_CACHE_LOGGED.store(false, std::sync::atomic::Ordering::SeqCst);
    tracing::info!("ui_thread_probe: resolved main-window HWND {found:#x} via EnumWindows");
    Some(found)
}

/// Sweep this process's own top-level windows and pick one to probe.
///
/// Mirrors the `EnumWindows` + `GetWindowThreadProcessId` pattern already used
/// at `window_manager.rs:132`/`:188` — with the one difference that those
/// enumerate *other* processes' windows and this one deliberately matches only
/// `GetCurrentProcessId()`.
///
/// # Why this sweep reads NO window text — trap 1, and it bites here
///
/// This resolver used to prefer the window titled `"Qontinui Runner"`, via
/// `GetWindowTextLengthW` + `GetWindowTextW`. Those two are safe on *other*
/// processes' windows — where the OS hands back a cached caption — and are a
/// **blocking, untimed `SendMessage`** for a window owned by the CALLING
/// process: `WM_GETTEXTLENGTH`/`WM_GETTEXT` go to the owning thread's message
/// queue and the caller waits, with no timeout and no `SMTO_ABORTIFHUNG`.
/// Since the filter above selects exactly this process's windows, the title
/// read was a blocking round-trip to the very thread the resolver exists to
/// let a detector observe — and the sweep is the fallback that runs precisely
/// when the startup cache is gone. Three consumers park on it:
/// `health_monitor`'s detector rung (which would then share fate with its
/// subject, taking `/livez` wedge detection down with it), the `close-request`
/// verdict in `mcp/ui_bridge/page.rs`, and `ui_error::native_ui_probe_verdict`
/// → every `derived_status` sink.
///
/// The remaining calls are all message-free window-table reads:
/// `GetWindowThreadProcessId`, `IsWindowVisible`, and `IsWindow` (in
/// [`main_hwnd`]).
///
/// **Losing the title match costs nothing.** Every window this process owns —
/// the main window and every pop-out terminal — is created on the SAME tao
/// thread and pumped by the SAME message loop, so a `WM_NULL` round-trip to a
/// pop-out answers the identical liveness question. The first visible
/// own-process top-level window is therefore a sufficient probe target, and
/// the memo is self-healing via `IsWindow` if that window later goes away.
///
/// `allow(dead_code)`: reachable only through [`main_hwnd`]; see the note there.
#[allow(dead_code)]
#[cfg(windows)]
fn resolve_own_main_window() -> Option<isize> {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, TRUE};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
    };

    /// `(first visible own-process window, our pid)`.
    struct Sweep {
        first: Option<isize>,
        pid: u32,
    }

    unsafe extern "system" fn enum_callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` is the `&mut Sweep` handed to `EnumWindows` below,
        // which outlives the (synchronous) enumeration.
        let sweep = unsafe { &mut *(lparam as *mut Sweep) };

        let mut wnd_pid: u32 = 0;
        // SAFETY: read-only window-table queries. Neither sends a message, so
        // neither can block on this process's own (possibly hung) UI thread.
        unsafe { GetWindowThreadProcessId(hwnd, &mut wnd_pid) };
        if wnd_pid != sweep.pid {
            return TRUE;
        }
        if unsafe { IsWindowVisible(hwnd) } == 0 {
            return TRUE;
        }

        sweep.first = Some(hwnd as isize);
        0 // stop enumerating — any window of ours rides the same message loop
    }

    let mut sweep = Sweep {
        first: None,
        pid: std::process::id(),
    };
    // SAFETY: `enum_callback` only dereferences `lparam` as `&mut Sweep`, and
    // `sweep` is alive for the whole synchronous call.
    unsafe {
        EnumWindows(Some(enum_callback), &mut sweep as *mut Sweep as LPARAM);
    }
    sweep.first
}

// ── Non-Windows stub ────────────────────────────────────────────────────────
//
// There is no portable equivalent of an HWND. Linux needs none: its probe puts
// a job into the queue of the window thread (`window_thread`) and asks
// [`main_window_exists`] for the rest. The stub keeps every call site
// `cfg`-free.

/// No-op on non-Windows: there is no HWND to cache.
#[cfg(not(windows))]
pub fn set_main_hwnd(_hwnd: isize) {}

/// No-op on non-Windows: there is no HWND to invalidate.
#[cfg(not(windows))]
pub fn invalidate_main_hwnd() {}

/// Always `None` on non-Windows: there is no HWND to resolve.
#[allow(dead_code)]
#[cfg(not(windows))]
pub fn main_hwnd() -> Option<isize> {
    None
}

/// Whether there is a main window that could be frozen. Never touches the event
/// loop, so a detector may ask.
pub fn main_window_exists() -> bool {
    #[cfg(windows)]
    {
        main_hwnd().is_some()
    }
    #[cfg(target_os = "linux")]
    {
        crate::webview_recovery::main_window_exists()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        // No probe, so nothing may be concluded from a window.
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every invariant of the cache slot, asserted in ONE test on purpose:
    /// `MAIN_HWND` is a process-global static, so two `#[test]` fns touching it
    /// would race under the default parallel test runner.
    ///
    /// 1. The null sentinel is never cached — storing it would make "cached a
    ///    bogus handle" indistinguishable from "startup never ran", and the
    ///    `EnumWindows` fallback would then be skipped forever.
    /// 2. A cached handle is **validated, not trusted**: `0x4242` is not a live
    ///    window, so `main_hwnd()` must NOT hand it back. This is the whole
    ///    handback fix — before it, a `webview_recovery` recreate left a dead
    ///    handle memoized and the native-hang probe reported UNKNOWN for the
    ///    rest of the process's life.
    /// 3. A failed validation clears the slot, so the next call re-resolves
    ///    instead of re-validating a handle already known to be dead.
    /// 4. [`invalidate_main_hwnd`] clears the slot outright — the explicit door
    ///    `webview_recovery` calls when it destroys the window.
    #[cfg(windows)]
    #[test]
    fn cache_slot_rejects_null_validates_and_can_be_invalidated() {
        let previous = MAIN_HWND.load(std::sync::atomic::Ordering::SeqCst);

        // (1) the null sentinel is refused
        MAIN_HWND.store(0, std::sync::atomic::Ordering::SeqCst);
        set_main_hwnd(0);
        assert_eq!(
            MAIN_HWND.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a null HWND must not be stored"
        );

        // (2) a stored-but-dead handle is never handed out
        set_main_hwnd(0x4242);
        assert_eq!(
            MAIN_HWND.load(std::sync::atomic::Ordering::SeqCst),
            0x4242,
            "set_main_hwnd should store a non-null handle"
        );
        assert_ne!(
            main_hwnd(),
            Some(0x4242),
            "a cached handle that is not a live window must not be returned — that is \
             exactly the stale-memo bug this validation closes"
        );

        // (3) the failed validation cleared the slot (the EnumWindows sweep in
        // a headless test process finds nothing to memoize in its place)
        assert_ne!(
            MAIN_HWND.load(std::sync::atomic::Ordering::SeqCst),
            0x4242,
            "a handle that failed IsWindow must not stay cached"
        );

        // (4) the explicit invalidation door empties the slot
        set_main_hwnd(0x4343);
        invalidate_main_hwnd();
        assert_eq!(
            MAIN_HWND.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "invalidate_main_hwnd must clear the cache"
        );

        MAIN_HWND.store(previous, std::sync::atomic::Ordering::SeqCst);
    }

    /// REGRESSION (pre-PR review finding 1, trap 1 reintroduced).
    ///
    /// The fallback sweep must never read a window's TEXT. For a window owned
    /// by the calling process, `GetWindowTextLengthW`/`GetWindowTextW` are a
    /// blocking, untimed `SendMessage` (`WM_GETTEXTLENGTH`/`WM_GETTEXT`) to
    /// the owning thread — and the sweep filters to `GetCurrentProcessId()`,
    /// so it selects exactly the windows for which the call is a round-trip to
    /// the thread the probe exists to observe. Three consumers park on it: the
    /// health monitor's detector rung, `close-request`, and every
    /// `derived_status` sink.
    ///
    /// This is a SOURCE assertion on purpose: the behavioural version needs a
    /// genuinely hung UI thread, which no unit test can produce. It scans the
    /// module's own text with the test module and all comments removed, so
    /// neither the prose above nor these very assertions (both of which name
    /// the banned calls deliberately) can make it vacuous — and the negative
    /// control proves the stripping did not eat the code it is meant to check.
    #[test]
    fn the_hwnd_sweep_never_reads_window_text() {
        // Spelled in halves so the needles themselves are not present in the
        // scanned text — the test module is stripped below in any case, but a
        // guard that can pass by quoting itself is not a guard.
        let banned = [
            concat!("GetWindow", "Text"),
            concat!("Send", "Message"),
            concat!("WM_", "GETTEXT"),
        ];
        let src = include_str!("ui_thread_probe.rs");
        let production = src
            .split_once("#[cfg(test)]")
            .map(|(head, _)| head)
            .expect("this module has a test block to split on");
        let code: String = production
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for needle in banned {
            assert!(
                !code.contains(needle),
                "`{needle}` is back in ui_thread_probe.rs — for an OWN-process window that \
                 blocks, untimed, on the UI thread this module exists to observe"
            );
        }
        // Negative control: the stripper must not have eaten the whole file.
        assert!(
            code.contains("GetWindowThreadProcessId")
                && code.contains("IsWindowVisible")
                && code.contains("fn resolve_own_main_window"),
            "comment/test stripping ate the code — the assertions above would be vacuous"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_stub_is_always_none() {
        set_main_hwnd(0x4242);
        invalidate_main_hwnd();
        assert_eq!(main_hwnd(), None);
    }
}
