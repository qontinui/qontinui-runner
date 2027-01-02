/**
 * useUIBridgeEventHandler
 *
 * React hook that listens for Tauri `ui-bridge-request` events from the Rust backend
 * and responds with UI Bridge data via `ui-bridge-response` events.
 *
 * This enables the Axum HTTP server to communicate with the React UI Bridge,
 * allowing external tools (like Claude Code) to interact with the React UI.
 *
 * Architecture:
 * ```
 * External HTTP Client (e.g., Claude Code)
 *     | HTTP request
 *     v
 * Axum Server (mcp_api.rs /ui-bridge/* routes)
 *     | Tauri emit("ui-bridge-request", payload)
 *     v
 * This Hook (useUIBridgeEventHandler)
 *     | Uses useUIBridge() to access registry, executor, etc.
 *     v
 * Tauri emit("ui-bridge-response", response)
 *     | (Rust side can listen for this or use oneshot channel)
 *     v
 * Axum Server -> HTTP Response
 * ```
 */

import { useEffect, useLayoutEffect, useCallback, useRef } from "react";
import { listen, emit, type UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { useUIBridge } from "@qontinui/ui-bridge";
import type { StyleGuideConfig } from "@qontinui/ui-bridge";
import { createLogger } from "@/lib/logger";
import { describeThrown } from "@/lib/utils";

const log = createLogger("UIBridgeEventHandler");

import {
  useControlEvents,
  useDiscoveryEvents,
  usePageEvents,
  useDesignEvents,
  useChangeTrackingEvents,
  useDebugInspectEvents,
  useNetworkIdleEvents,
  useAISearchEvents,
  useWorkflowEvents,
  useMediaEvents,
  useAnnotationEvents,
  useTerminalsEvents,
  useGatedViewEvents,
} from "./ui-bridge-events";

import type { UIBridgeRequestPayload, UIBridgeResponsePayload } from "./ui-bridge-events/types";
import { MAIN_WINDOW_LABEL } from "@/lib/windowLabel";
import { answerPing, httpSendResponse, httpSendPong } from "./ui-bridge-events/utils";

/**
 * Hook that handles UI Bridge requests from Tauri events.
 *
 * This hook should be used inside the UIBridgeProvider to have access
 * to the registry and executor.
 */
export function useUIBridgeEventHandler(): void {
  const bridge = useUIBridge();
  // This window's own Tauri webview label ("main" for the primary window).
  // Stable for the window's lifetime — captured once in a ref. Used to (a)
  // ignore `ui-bridge-request` events addressed to a different window and
  // (b) stamp every response so the Rust dispatcher pairs it under the right
  // (windowLabel, requestId) key. See Phase 0 of the pop-out terminal plan.
  const myWindowLabelRef = useRef<string>(getCurrentWindow().label);
  const bridgeRef = useRef(bridge);
  const loadedStyleGuideRef = useRef<StyleGuideConfig | null>(null);
  const changeTrackerRef = useRef<InstanceType<
    typeof import("@qontinui/ui-bridge/ai").ChangeTracker
  > | null>(null);
  const networkTrackerRef = useRef<InstanceType<
    typeof import("@qontinui/ui-bridge").NetworkRequestTracker
  > | null>(null);
  const idleDetectorRef = useRef<InstanceType<
    typeof import("@qontinui/ui-bridge").CompositeIdleDetector
  > | null>(null);

  // Keep bridge ref updated via useLayoutEffect to minimize the gap between
  // rerender and ref update. IPC events arriving in the gap will use the
  // previous bridge reference, which is acceptable.
  useLayoutEffect(() => {
    bridgeRef.current = bridge;
  }, [bridge]);

  /**
   * Send a response back to the Rust backend
   */
  const sendResponse = useCallback(async (response: UIBridgeResponsePayload) => {
    // Stamp this window's label so the Rust dispatcher pairs the response
    // under the same (windowLabel, requestId) key the request was stored
    // under. Defaulting omitted labels to "main" on the Rust side keeps this
    // backward-compatible, but stamping explicitly is what makes multi-window
    // routing unambiguous.
    if (response.windowLabel === undefined) {
      response = { ...response, windowLabel: myWindowLabelRef.current };
    }
    // Send via HTTP first (primary). The Tauri emit path suffers from
    // double-serialization: Tauri serializes the payload to JSON for IPC,
    // then the Rust listener deserializes via serde_json::from_str(event.payload()).
    // This can mangle nested data structures (elements arrays become empty
    // or truncated). The HTTP path sends raw JSON directly, avoiding this issue.
    //
    // Only fall back to Tauri emit if HTTP fails (e.g., API port not bound yet).
    const httpOk = await httpSendResponse(response);
    if (httpOk) {
      log.debug(`HTTP sent response for ${response.type}:`, response.requestId);
      return;
    }
    // HTTP failed — fall back to Tauri emit
    try {
      await emit("ui-bridge-response", response);
      log.debug(`Tauri emit sent response for ${response.type}:`, response.requestId);
    } catch {
      // Both channels failed — response is lost
      console.error(
        `[UIBridgeEventHandler] Both HTTP and Tauri emit failed for ${response.type}:`,
        response.requestId,
      );
    }
  }, []);

  // Build the shared context for sub-hooks
  const context = {
    bridgeRef,
    sendResponse,
    loadedStyleGuideRef,
    changeTrackerRef,
    networkTrackerRef,
    idleDetectorRef,
  };

  // Initialize sub-hook handlers
  const handleControl = useControlEvents(context);
  const handleDiscovery = useDiscoveryEvents(context);
  const handlePage = usePageEvents(context);
  const handleDesign = useDesignEvents(context);
  const handleChangeTracking = useChangeTrackingEvents(context);
  const handleDebugInspect = useDebugInspectEvents(context);
  const handleNetworkIdle = useNetworkIdleEvents(context);
  const handleAISearch = useAISearchEvents(context);
  const handleWorkflow = useWorkflowEvents(context);
  const handleMedia = useMediaEvents(context);
  const handleAnnotations = useAnnotationEvents(context);
  const handleTerminals = useTerminalsEvents(context);
  const handleGatedViews = useGatedViewEvents(context);

  /**
   * Handle incoming UI Bridge requests
   */
  const handleRequest = useCallback(
    async (payload: UIBridgeRequestPayload) => {
      const { requestId, type } = payload;
      const currentBridge = bridgeRef.current;

      log.debug(`Received request: ${type}`, requestId);

      // Check if UI Bridge is available
      if (!currentBridge.available) {
        await sendResponse({
          requestId,
          type,
          success: false,
          error: "UI Bridge is not available",
          timestamp: Date.now(),
        });
        return;
      }

      try {
        // Chain sub-hooks: first one to return true wins
        const handlers = [
          handleControl,
          handleDiscovery,
          handlePage,
          handleDesign,
          handleChangeTracking,
          handleDebugInspect,
          handleNetworkIdle,
          handleAISearch,
          handleWorkflow,
          handleMedia,
          handleAnnotations,
          handleTerminals,
          handleGatedViews,
        ];

        for (const handler of handlers) {
          const handled = await handler(payload);
          if (handled) return;
        }

        // No handler matched — unknown request type
        await sendResponse({
          requestId,
          type,
          success: false,
          error: `Unknown request type: ${type}`,
          timestamp: Date.now(),
        });
      } catch (error) {
        console.error(`[UIBridgeEventHandler] Error handling ${type}:`, error);
        await sendResponse({
          requestId,
          type,
          success: false,
          error: describeThrown(error, `Failed to handle ${type}`),
          timestamp: Date.now(),
        });
      }
    },
    [
      sendResponse,
      handleControl,
      handleDiscovery,
      handlePage,
      handleDesign,
      handleChangeTracking,
      handleDebugInspect,
      handleNetworkIdle,
      handleAISearch,
      handleWorkflow,
      handleMedia,
      handleAnnotations,
      handleTerminals,
    ],
  );

  // Set up the Tauri event listener
  useEffect(() => {
    let unlisten: UnlistenFn | null = null;
    let isMounted = true;

    const setupListener = async () => {
      try {
        log.debug("Setting up ui-bridge-request listener");

        const onRequest = (event: { payload: UIBridgeRequestPayload }) => {
          if (!isMounted) {
            log.debug("Component unmounted, ignoring event");
            return;
          }

          const payload = event.payload;

          // A request runs in one window. Rust stamps `windowLabel` only when
          // the target is not the main window, so one without it is for main: an
          // ordinary pop-out registers the same components, and answering too
          // would carry every action out twice.
          const target = payload.windowLabel || MAIN_WINDOW_LABEL;
          if (target !== myWindowLabelRef.current) {
            log.debug(
              `Ignoring request for window '${target}' (this window is '${myWindowLabelRef.current}')`,
            );
            return;
          }

          log.debug("Received event:", payload.type, payload.requestId);

          // Handle the request asynchronously
          handleRequest(payload).catch((error) => {
            console.error("[UIBridgeEventHandler] Unhandled error in request handler:", error);
          });
        };
        // Subscribed under this window's label: the default target receives
        // what Rust emits to any other window as well.
        unlisten = await listen<UIBridgeRequestPayload>("ui-bridge-request", onRequest, {
          target: myWindowLabelRef.current,
        });

        // Listen for ping and respond with pong (Tauri event + HTTP fallback).
        // Reaching this callback AT ALL means the native event loop delivered
        // the ping, so both legs below carry "event" provenance — including
        // the HTTP fallback, where only the JS→Rust return trip failed.
        //
        // Every pong carries this window's label. The ping is a broadcast, so
        // pop-out terminal windows answer it too; Rust counts a pong as
        // evidence that the MAIN window is alive only when it is labeled with
        // the main window's label, so a live pop-out can no longer keep a
        // crashed main renderer reading healthy (plan
        // 2026-09-19-runner-render-process-crash-recovery-is-a-no-op-and-popout-pongs-mask-it).
        //
        // HTTP FIRST, the Tauri event as fallback: a JS `emit` is an async
        // Tauri command run on the runner's `app-rt`, so a starved `app-rt`
        // swallowed every event pong and the runner read a pumping UI as
        // wedged. The HTTP route is served on the API's own runtime. See
        // `answerPing`.
        const unlistenPing = await listen("ui-bridge-ping", async () => {
          await answerPing(myWindowLabelRef.current, (payload) => emit("ui-bridge-pong", payload));
        });

        // Also set up a periodic HTTP pong as a safety net in case
        // Tauri events from JS→Rust stop working (WebView2 IPC issue).
        //
        // KEEP THIS. It covers a real failure mode, and deleting it would
        // reopen that one. But it is tagged "safety-net" because it proves
        // only that this renderer is alive: WebView2 runs fetch() in the
        // browser/network process, so it keeps succeeding while the host's
        // native UI thread is hung and the window will not even close. Rust
        // keeps a separate event-provenance clock so the two cases are
        // distinguishable — see the 2026-08-19 plan.
        const pongInterval = setInterval(() => {
          httpSendPong("safety-net", myWindowLabelRef.current).catch(() => {});
        }, 3000);

        log.debug("Listener set up successfully");

        // Signal readiness immediately rather than waiting for next ping cycle.
        // This unblocks any Rust-side requests waiting on the readiness gate.
        // "safety-net": nothing was delivered to trigger it, so it asserts
        // only that this renderer mounted. Labeled like every other pong: the
        // readiness gate waits for the MAIN window, so a pop-out mounting must
        // not open it.
        httpSendPong("safety-net", myWindowLabelRef.current).catch(() => {});

        // Store ping unlisten for cleanup
        const originalUnlisten = unlisten;
        unlisten = () => {
          originalUnlisten?.();
          unlistenPing();
          clearInterval(pongInterval);
        };
      } catch (error) {
        console.error("[UIBridgeEventHandler] Failed to set up listener:", error);
      }
    };

    // Log page unload for diagnostics (no pending-request tracking to clean up)
    const handleBeforeUnload = () => {
      log.debug("Page unloading, cleaning up");
    };
    window.addEventListener("beforeunload", handleBeforeUnload);

    setupListener();

    return () => {
      log.debug("Cleaning up listener");
      isMounted = false;
      window.removeEventListener("beforeunload", handleBeforeUnload);
      if (unlisten) {
        unlisten();
      }
      if (networkTrackerRef.current) {
        networkTrackerRef.current.destroy();
        networkTrackerRef.current = null;
      }
      if (idleDetectorRef.current) {
        idleDetectorRef.current.destroy();
        idleDetectorRef.current = null;
      }
    };
  }, [handleRequest]);
}

/**
 * Component wrapper for the hook (for easier usage in JSX)
 */
export function UIBridgeEventHandler(): null {
  useUIBridgeEventHandler();
  return null;
}
