// First: it runs before the modules below, so that it hears their errors too.
import "./lib/install-window-errors";
import React from "react";
import ReactDOM from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { setDevelopmentMode } from "@qontinui/navigation";
import { ProductModeProvider } from "./contexts/ProductModeContext";
import { FeatureDisclosureProvider } from "./contexts/FeatureDisclosureContext";
import App from "./App";
import ErrorBoundary from "./ErrorBoundary";
import { setScriptEmitter, TauriScriptEmitter } from "./lib/step-output-handlers/script-emitter";
import { installNativeClipboardShim } from "./lib/clipboard";
import "./index.css";

// Set development mode for navigation (shows hidden items with badge)
if (import.meta.env.DEV) {
  setDevelopmentMode(true);
}

// Register the production ScriptEmitter so scripted-output handlers
// (see `src/lib/step-output-handlers/scripted-base.ts`) route through
// the Rust `emit_extraction_script` Tauri command instead of the noop
// fallback.  Guard on the presence of Tauri's injected globals so this
// is a no-op in non-Tauri contexts (unit tests, web builds) where the
// `invoke` import would throw on first use.  The env-var gate
// (`QONTINUI_SCRIPTED_OUTPUT=1`) and the `scripted_output.enabled`
// settings flag are enforced further down the stack — the TS side only
// installs the adapter.
//
// Runs at module-load time (before `ReactDOM.createRoot`) so the emitter
// is available the instant any async handler fires.
if (
  typeof window !== "undefined" &&
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  ((window as any).__TAURI_INTERNALS__ || (window as any).__TAURI__)
) {
  setScriptEmitter(new TauriScriptEmitter());
}

installNativeClipboardShim();

// Create a client for react-query
const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      staleTime: 1000 * 60, // 1 minute
      retry: 1,
    },
  },
});

const rootElement = document.getElementById("root");
if (!rootElement) {
  console.error("Root element not found!");
  document.body.innerHTML = '<div style="color: red; padding: 20px;">Root element not found!</div>';
} else {
  const tree = (
    <QueryClientProvider client={queryClient}>
      <ErrorBoundary>
        {/*
          FeatureDisclosureProvider wraps ProductModeProvider, not the other
          way round: the effective product mode is DERIVED from the "visual"
          disclosure (mode is pinned to "ai" while it is off), so the
          disclosure state has to be in scope when the mode is computed.
        */}
        <FeatureDisclosureProvider>
          <ProductModeProvider>
            <App />
          </ProductModeProvider>
        </FeatureDisclosureProvider>
      </ErrorBoundary>
    </QueryClientProvider>
  );

  // StrictMode is intentionally DEV-only. In React 18, <React.StrictMode>
  // double-invokes effects (mount → unmount → remount) — and that double
  // invocation is NOT stripped from production builds, only its dev console
  // warnings are. With the prior unconditional StrictMode, the
  // mount→unmount→remount churn raced the async `listen()` in the UI Bridge
  // handlers and accumulated duplicate Tauri listeners in the shipped
  // headless build (PR #473 round-2 falsification: one /page/evaluate ran a
  // command 4× on a fresh single-window instance). The handlers are now
  // individually hardened (singleton subscription + request_id dedupe), but
  // we also keep StrictMode's intentional double-mount out of production so
  // shipped builds don't pay for — or get surprised by — dev-only behavior.
  ReactDOM.createRoot(rootElement, {
    // Each boundary reports what it caught; React's own line would be a second.
    onCaughtError: () => {},
  }).render(import.meta.env.DEV ? <React.StrictMode>{tree}</React.StrictMode> : tree);
}
