// @vitest-environment jsdom
/**
 * The pages that ask before they delete, disconnect or reset. Each row renders
 * the real page and the real dialog; only Tauri `invoke`, `fetch` and the
 * browser store are in our hands. Checked for every row: the question's words,
 * that nothing happens while it is open or after Cancel, that the act runs once
 * after the answer, and that its result, good or bad, is on the page.
 */

import { act, useState, type ReactElement, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

// The build writes this in; the tests have no build.
vi.hoisted(() => void ((globalThis as { __APP_VERSION__?: string }).__APP_VERSION__ = "test"));

const runner = vi.hoisted(() => ({
  /** What reads answer, by command name or "GET /path". */
  reads: {} as Record<string, unknown>,
  /** Commands and requests that are refused with "disk full". */
  refuses: new Set<string>(),
  calls: [] as Array<{ name: string; args?: Record<string, unknown> }>,
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: async (command: string, args?: Record<string, unknown>) => {
    // `setting_get` and `setting_set` are one command for every setting.
    const name = command.startsWith("setting_")
      ? `${command} ${Object.values(args ?? {})[0]}`
      : command;
    runner.calls.push({ name, args });
    if (runner.refuses.has(name)) throw "disk full";
    return runner.reads[name] ?? null;
  },
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: async () => () => {}, emit: async () => {} }));
vi.mock("@tauri-apps/plugin-dialog", () => ({
  confirm: () => Promise.reject(new Error("the system dialog was used")),
  open: async () => null,
}));
// Polls the runner by itself and has no part in the questions.
vi.mock("@/components/settings/EgressPrivacyPanel", () => ({ EgressPrivacyPanel: () => null }));
// A subscription over the runner's GraphQL door.
vi.mock("@/hooks/graphql", async (actual) => ({
  ...(await actual<object>()),
  useTaskRunProgress: () => ({}),
}));
// The editor and the graph come from a package; the page's handler is ours.
vi.mock("@qontinui/workflow-ui/state-machine", async (actual) => ({
  ...(await actual<object>()),
  TransitionEditor: ({ onDelete }: { onDelete: (id: string) => void }) => (
    <button onClick={() => onDelete("tr1")}>Delete transition</button>
  ),
}));
vi.mock("@/pages/state-machine/UIBridgeStateGraph", () => ({ UIBridgeStateGraph: () => null }));
// The terminal page around the zone panel: no tabs, one zone.
vi.mock("@/components/terminal/contexts", async (actual) => ({
  ...(await actual<object>()),
  useTerminalSession: () => ({
    tabs: [],
    pageId: "default",
    sessionStates: {},
    zoneLayout: {
      assignments: {},
      focusedZone: 0,
      layout: { zones: [{}] },
      layoutId: "single",
      unassignedTabIds: [],
      exitedUnassignedTabIds: [],
    },
  }),
  useZoneMetadata: () => ({
    labelsAndTags: { zoneLabels: {}, zoneNotes: {}, labelColorMap: {}, pinnedZones: new Set() },
  }),
  useUIStateCx: () => ({ state: { controlPanelCollapsed: false }, dispatch: () => {} }),
}));
// Help menus, the hand-over of a session and the tenant picker need the whole app around them.
vi.mock("@/components/tutorial", () => ({
  TutorialTrigger: () => null,
  PageTutorialMenu: () => null,
}));
vi.mock("@/components/session/HandoffPanel", () => ({ HandoffPanel: () => null }));
vi.mock("@/components/terminal/SpawnTenantPicker", async (actual) => ({
  ...(await actual<object>()),
  SpawnTenantPicker: () => null,
}));
vi.mock("@/contexts", async (actual) => ({
  ...(await actual<object>()),
  useAutoContinue: () => ({ enabled: false, loading: false, toggle: () => {} }),
}));

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { ConfirmActionHost } from "./confirmAction";
import { ModelRoutingSection } from "@/components/settings/ai-settings/ModelRoutingSection";
import { WebIntegrationSettings } from "@/components/settings/WebIntegrationSettings";
import { SchedulerTab } from "@/components/scheduler/SchedulerTab";
import { TriggersTab } from "@/components/triggers/TriggersTab";
import { ProcessManagerTab } from "@/components/process-manager/ProcessManagerTab";
import { CategoryManager } from "@/components/findings/CategoryManager";
import EvaluationDashboard from "@/components/evaluation/EvaluationDashboard";
import { ImageQualityTestsPage } from "@/pages/ImageQualityTestsPage";
import { InstalledTab } from "@/pages/wrappers/InstalledTab";
import { SettingsTab } from "@/pages/wrappers/SettingsTab";
import { PromptSnippetBuilderTab } from "@/components/PromptSnippetBuilderTab";
import { ContextList } from "@/components/contexts/ContextList";
import { ElementDescriptionPanel } from "@/components/ui-bridge/ElementDescriptionPanel";
import { DisplayModeSelect } from "@/components/playwright-test-builder/ScriptEditorForm";
import { ElementDescriptionService } from "@/services/element-description-service";
import { addCustomCategory, getAllCategories } from "@/services/FindingCategories";
import { AiTab } from "@/components/AiTab";
import { PlaybookPanel } from "@/components/adaptive-learning/PlaybookPanel";
import { WatcherManagementPanel } from "@/components/activity-timeline/WatcherManagementPanel";
import { ExecutionReport } from "@/components/findings/ExecutionReport";
import { EvalSpecsTab } from "@/components/meta-optimizer/EvalSpecsTab";
import { ObservationBrowser } from "@/components/observations/ObservationBrowser";
import { OrchestrationLoopPanel } from "@/components/orchestration-loop/OrchestrationLoopPanel";
import { TourCatalog } from "@/components/product-tour/TourCatalog";
import { AiSettings } from "@/components/settings/AiSettings";
import { AppFreshnessSettings } from "@/components/settings/AppFreshnessSettings";
import { RunnerInstancesSettings } from "@/components/settings/RunnerInstancesSettings";
import { SelfHealingSettings } from "@/components/settings/SelfHealingSettings";
import { SessionQueryBar } from "@/components/terminal/SessionQueryBar";
import { ReviewNotesList } from "@/components/terminal/SessionReviewPanel";
import { parseQuery } from "@/components/terminal/sessionQuery";
import { chipCounts } from "@/components/terminal/sessionQueryChips";
import { profileSettingKey } from "@/components/terminal/zoneProfileStorage";
import { ZoneControlPanel } from "@/components/terminal/ZoneControlPanel";
import { ZoneProfilePicker } from "@/components/terminal/ZoneProfilePicker";
import { AiGeneratePanel } from "@/components/workflow-builder/AiGeneratePanel";
import { PromptTemplateEditor } from "@/components/workflow-builder/PromptTemplateEditor";
import {
  isUsingGlobalCustomTemplate,
  saveGlobalPromptTemplate,
} from "@/components/workflow-builder/prompt-template-constants";
import { WorkflowQueueTab } from "@/components/workflow-queue/WorkflowQueueTab";
import { ToastProvider } from "@/contexts/ToastContext";
import { instanceStorage } from "@/lib/instance-storage";
import { GlobalIssuesPanel } from "@/pages/specs/GlobalIssuesPanel";
import { SpecIssuesPanel } from "@/pages/specs/SpecIssuesPanel";
import { UIBridgeStateMachinePage } from "@/pages/state-machine/UIBridgeStateMachinePage";
import { ProjectCoordinator } from "@/pages/ui-bridge-integration/ProjectCoordinator";
import { findingsTracker } from "@/services/FindingsTracker";
import { PRODUCT_TOURS_STORAGE_KEY } from "@/types/product-tour";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const byId = (id: string) =>
  document.querySelector<HTMLButtonElement>(`[data-ui-bridge-id="${id}"]`);
const called = (name: string) => runner.calls.filter((c) => c.name === name).length;
const settle = () => act(async () => void (await new Promise((r) => setTimeout(r, 20))));

let root: Root;
let container: HTMLDivElement;

/** The element with this title, aria-label or exact text, pressed. */
async function press(name: string): Promise<void> {
  const hit = [...container.querySelectorAll<HTMLElement>("button, td, [role=button]")].find((el) =>
    [el.title, el.getAttribute("aria-label"), el.textContent?.trim()].includes(name),
  );
  if (!hit) throw new Error(`no "${name}" on the page: ${container.textContent?.slice(0, 600)}`);
  await act(async () => hit.click());
  await settle();
}

async function type(selector: string, value: string): Promise<void> {
  const input = container.querySelector<HTMLInputElement>(selector);
  if (!input) throw new Error(`no ${selector}`);
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(input, value);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

async function show(page: ReactElement): Promise<void> {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  await act(async () =>
    root.render(
      <QueryClientProvider client={client}>
        {page}
        <ConfirmActionHost />
      </QueryClientProvider>,
    ),
  );
  await settle();
}

const log = () => {};
const PAGE = "https://shop.test/cart";
const element = { id: "buy", type: "button", label: "Buy" } as never;
const savedDescriptions = () => ElementDescriptionService.loadDescriptions(PAGE).size;
const ownCategory = (id: string, name: string) =>
  addCustomCategory({
    id,
    name,
    description: "",
    icon: "Bug",
    color: "blue",
    defaultActionType: "manual",
  });
const ownCategories = () => getAllCategories().filter((c) => !c.isBuiltIn).length;
const storeRefuses = (method: "setItem" | "removeItem") => () => {
  vi.spyOn(Storage.prototype, method).mockImplementation(() => {
    throw new Error("disk full");
  });
};

interface Place {
  place: string;
  reads?: Record<string, unknown>;
  before?: () => void;
  page: ReactElement;
  /** From the opened page to the open question. */
  ask: () => Promise<void>;
  title: string;
  message: string;
  button: string;
  /** How often the act has run: the key of its command or request, or a count. */
  acted: string | (() => number);
  /** Makes the act fail, when `acted` is not a key. */
  refuse?: () => void;
  done: string;
  failed: string;
}

const task = { id: "t1", name: "nightly build", enabled: true, schedule: {}, task: {} };
const trigger = { id: "g1", name: "on push", enabled: true, trigger_type: "webhook", config: {} };
const wrapper = { id: "w1", version: "1.0.0", manifest: { id: "w1", displayName: "Figma" } };
const WEB_ON = {
  enabled: true,
  backendUrl: "https://api.example.test",
  webBaseUrl: "",
  runnerTokenMasked: "",
  runnerId: "r1",
  lastHeartbeatAt: null,
  registrationError: null,
  wsConnected: true,
  settingsFault: null,
};
const credential = { name: "FIGMA_KEY", secret: true, hasValue: true };
const settingsTab = (required: boolean) => (
  <SettingsTab
    wrapperId="w1"
    manifest={{ ...wrapper.manifest, envVars: [{ ...credential, required }] } as never}
  />
);
const context = {
  id: "c1",
  name: "House style",
  scope: "user",
  enabled: true,
  content: "",
  tags: [],
};

/** The app's toasts, as text on the page. */
function Toasts({ children }: { children: ReactNode }) {
  const [text, setText] = useState("");
  return (
    <ToastProvider showToast={setText}>
      {children}
      <output>{text}</output>
    </ToastProvider>
  );
}

const WORKSPACES = "qontinui-workspaces";
const PROFILES = profileSettingKey("default");
const profile = { layoutId: "quad", labels: {}, notes: {}, pins: [], autoApprovePatterns: [] };
const profilePicker = (
  <Toasts>
    <ZoneProfilePicker
      currentLayoutId={"quad" as never}
      zoneLabels={{}}
      zoneNotes={{}}
      pinnedZones={new Set()}
      autoApprovePatterns={[]}
      onLoadProfile={log}
    />
  </Toasts>
);
const openProfiles = () => act(async () => container.querySelector("button")?.click());
const saveProfileAs = async (name: string) => {
  await openProfiles();
  await press("Save current configuration");
  await type("#zone-profile-name-input", name);
  await press("Save profile");
};
/** The names of the profiles as last stored. */
const storedProfiles = () => {
  const last = runner.calls.filter((c) => c.name === `setting_set ${PROFILES}`).at(-1);
  return Object.keys((last?.args?.value as object | undefined) ?? {});
};
const olConfig = { id: "o1", name: "Overnight", config_json: {}, is_favorite: false };
const openLibrary = (button: string) => async () => {
  await press("Library");
  await press(button);
};
const tours = () => instanceStorage.getJSON<unknown[]>(PRODUCT_TOURS_STORAGE_KEY, []).length;
const issue = {
  id: "k1",
  title: "Blank page",
  description: "",
  status: "active",
  severity: "high",
  category: "layout",
  scope_type: "global",
  scope_tags: [],
  provenance: "user",
  detection_method: "manual",
  created_at: "2026-01-01T00:00:00Z",
};
const KEY_GONE =
  "Work that uses it may fail until you enter a new one. Qontinui cannot show you the old one. This cannot be undone.";
const line = (id: string, at: number) => ({
  id,
  timestamp: at,
  actionId: id,
  sessionId: id,
  source: "prompt",
  line: `say ${id}`,
});
const aiTab = (...ids: string[]) => (
  <AiTab
    aiOutputLines={ids.map((id, i) => line(id, 1000 + i)) as never}
    onClearAiOutput={log}
    onNavigateToLibrary={log}
  />
);
const manageRuns = async () => {
  await act(async () => container.querySelector(".lucide-history")?.closest("button")?.click());
  await press("Manage runs");
};
let notesDiscarded = 0;
let noteRefused = false;

const PLACES: Place[] = [
  {
    place: "saved loop configuration",
    reads: { ol_list_configs: [olConfig] },
    page: <OrchestrationLoopPanel />,
    ask: openLibrary("Delete"),
    title: 'Delete the configuration "Overnight"?',
    message:
      "Its saved settings are deleted. Your other configurations stay. This cannot be undone.",
    button: "Delete",
    acted: "ol_delete_config",
    done: 'The configuration "Overnight" is deleted.',
    failed: 'The configuration "Overnight" was not deleted: disk full',
  },
  {
    place: "saved loop configuration, overwritten",
    reads: { ol_list_configs: [olConfig] },
    page: <OrchestrationLoopPanel />,
    ask: openLibrary("Overwrite with current settings"),
    title: 'Overwrite the configuration "Overnight"?',
    message: "Its saved settings are replaced by the ones in the form now. This cannot be undone.",
    button: "Overwrite",
    acted: "ol_update_config",
    done: 'The configuration "Overnight" is overwritten.',
    failed: 'The configuration "Overnight" was not overwritten: disk full',
  },
  {
    place: "watcher",
    reads: { list_watchers: [{ id: "w1", name: "Errors", scheduleJson: "{}", actionJson: "{}" }] },
    page: <WatcherManagementPanel />,
    ask: () => press("Delete"),
    title: 'Delete the watcher "Errors"?',
    message:
      "Its query, its prompt, its schedule and its last result are deleted. The activity timeline stays. This cannot be undone.",
    button: "Delete",
    acted: "delete_watcher",
    done: 'The watcher "Errors" is deleted.',
    failed: 'The watcher "Errors" was not deleted: disk full',
  },
  {
    place: "product tour",
    before: () =>
      void instanceStorage.setJSON(PRODUCT_TOURS_STORAGE_KEY, [
        {
          id: "t1",
          title: "First steps",
          subtitle: "",
          targetAudience: "new-user",
          pages: [],
          steps: [],
        },
      ]),
    page: <TourCatalog />,
    ask: () => press("Remove"),
    title: 'Remove the tour "First steps"?',
    message:
      "It is deleted from your saved tours. Files you exported stay. This cannot be undone; you can export it first.",
    button: "Remove",
    acted: () => 1 - tours(),
    refuse: storeRefuses("setItem"),
    done: 'The tour "First steps" is removed.',
    failed: 'The tour "First steps" was not removed: the change could not be saved.',
  },
  {
    place: "eval spec",
    reads: {
      get_eval_specs: [{ id: "e1", name: "Strict", test_cases: [], thresholds: {} }],
    },
    page: <EvalSpecsTab />,
    ask: () => press("Delete"),
    title: 'Delete the eval spec "Strict"?',
    message:
      "Its test cases and thresholds are deleted. Results it already gave stay. This cannot be undone.",
    button: "Delete",
    acted: "delete_eval_spec",
    done: 'The eval spec "Strict" is deleted.',
    failed: 'The eval spec "Strict" was not deleted: disk full',
  },
  {
    place: "known issue, in the list of all",
    reads: { list_known_issues: [issue] },
    page: <GlobalIssuesPanel />,
    ask: () => press("Delete issue"),
    title: 'Delete the issue "Blank page"?',
    message:
      "Its description and details are deleted. To keep it on record once it is solved, resolve it instead. This cannot be undone.",
    button: "Delete",
    acted: "delete_known_issue",
    done: 'The issue "Blank page" is deleted.',
    failed: 'The issue "Blank page" was not deleted: disk full',
  },
  {
    place: "selected known issues",
    reads: { list_known_issues: [issue] },
    page: <GlobalIssuesPanel />,
    ask: async () => {
      const boxes = container.querySelectorAll<HTMLElement>("input[type=checkbox]");
      await act(async () => boxes[boxes.length - 1]?.click());
      await press("Delete");
    },
    title: "Delete 1 issue?",
    message:
      "All selected issues are deleted, those the filter hides now too. To keep a solved one on record, resolve it instead. This cannot be undone.",
    button: "Delete",
    acted: "delete_known_issue",
    done: "1 issue deleted.",
    failed: "1 issue not deleted and still selected: disk full",
  },
  {
    place: "known issue of a spec",
    reads: { find_issues_for_spec: [issue] },
    page: <SpecIssuesPanel specId="s1" pageUrl="/" />,
    ask: () => press("Delete issue"),
    title: 'Delete the issue "Blank page"?',
    message:
      "Its description and details are deleted. To keep it on record once it is solved, resolve it instead. This cannot be undone.",
    button: "Delete",
    acted: "delete_known_issue",
    done: 'The issue "Blank page" is deleted.',
    failed: 'The issue "Blank page" was not deleted: disk full',
  },
  {
    place: "observation",
    reads: {
      "GET /observations/search": [{ id: 7, title: "Port 5433", preview: "", tags: [] }],
      "GET /observations/7": {
        id: 7,
        title: "Port 5433",
        content: "",
        tags: [],
        contentHash: "ab",
      },
    },
    page: <ObservationBrowser />,
    ask: async () => {
      await type("input", "port");
      await act(async () => {
        container
          .querySelector("input")
          ?.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
      });
      await settle();
      const row = [...container.querySelectorAll<HTMLElement>("*")].find(
        (el) => el.children.length === 0 && el.textContent === "Port 5433",
      );
      await act(async () => row?.click());
      await settle();
      await press("Delete");
    },
    title: 'Delete the observation "Port 5433"?',
    message:
      "AI tasks no longer get it as memory. Your other observations stay. This cannot be undone.",
    button: "Delete",
    acted: "DELETE /observations/7",
    done: 'The observation "Port 5433" is deleted.',
    failed: 'The observation "Port 5433" was not deleted: disk full',
  },
  {
    place: "generation template",
    reads: {
      "GET /prompts": [{ id: "p1", name: "My form", category: "Generation", content: "Hi" }],
      "GET /settings/ai": {},
    },
    page: <AiGeneratePanel onCreateManually={log} onNavigateToActiveRuns={log} />,
    ask: async () => {
      const open = [...container.querySelectorAll("button")].find((b) =>
        b.textContent?.includes("Templates"),
      );
      await act(async () => open?.click());
      await press("Delete template");
    },
    title: 'Delete the template "My form"?',
    message: "Text you already inserted from it stays. This cannot be undone.",
    button: "Delete",
    acted: "DELETE /prompts/p1",
    done: 'The template "My form" is deleted.',
    failed: 'The template "My form" was not deleted: disk full',
  },
  {
    place: "runner instance",
    reads: {
      get_runner_instances: [{ id: "i1", name: "second", port: 9877, running: false }],
      get_temp_spawn_placements: [],
      list_monitors_for_placement: { monitors: [] },
    },
    page: <RunnerInstancesSettings onLog={log} />,
    ask: () => press("Delete instance"),
    title: 'Delete the instance "second"?',
    message:
      "Its name, its port and its window placement are removed from the settings. Nothing else on your disk is deleted. You can add it again here.",
    button: "Delete",
    acted: "delete_runner_instance",
    done: 'The instance "second" is deleted.',
    failed: 'The instance "second" was not deleted: disk full',
  },
  {
    place: "saved project",
    reads: { list_saved_projects: [{ id: "p1", name: "Shop", path: "/shop", projectType: "web" }] },
    before: () => vi.stubGlobal("__TAURI_INTERNALS__", {}),
    page: <ProjectCoordinator />,
    ask: async () => {
      await press("Edit list");
      await press("Remove");
    },
    title: 'Remove the project "Shop"?',
    message:
      "It is removed from your saved projects. Its folder and its files stay. You can add it again.",
    button: "Remove",
    acted: "remove_saved_project",
    done: 'The project "Shop" is removed.',
    failed: 'The project "Shop" was not removed: disk full',
  },
  ...(
    [
      ["Claude", "claude_api"],
      ["Gemini", "gemini_api"],
    ] as const
  ).map(
    ([name, provider]): Place => ({
      place: `${name} API key`,
      reads: {
        get_ai_settings: { success: true, data: { provider } },
        has_ai_api_key: { success: true, data: { has_key: true } },
        get_provider_circuit_states: [],
        delete_ai_api_key_command: { success: true },
      },
      page: <AiSettings onLog={log} />,
      ask: () => press("Delete"),
      title: `Delete the ${name} API key?`,
      message: KEY_GONE,
      button: "Delete",
      acted: "delete_ai_api_key_command",
      done: `The ${name} API key is deleted.`,
      failed: `The ${name} API key was not deleted: disk full`,
    }),
  ),
  {
    place: "self-healing API key",
    reads: {
      get_self_healing_settings: {
        success: true,
        data: { llm_mode: "remote_api", api_provider: "open_ai" },
      },
      has_self_healing_api_key: { success: true, data: { has_key: true } },
      delete_self_healing_api_key: { success: true },
    },
    page: <SelfHealingSettings onLog={log} />,
    ask: () => press("Remove"),
    title: "Remove the API key for OpenAI?",
    message:
      "Self-healing with it may fail until you enter a new one. Qontinui cannot show you the old one. This cannot be undone.",
    button: "Remove",
    acted: "delete_self_healing_api_key",
    done: "The API key for OpenAI is removed.",
    failed: "The API key for OpenAI was not removed: disk full",
  },
  {
    place: "stored commands of an app",
    reads: {
      "GET /apps": [
        {
          appId: "shop",
          displayName: "Shop",
          repoRoot: "/shop",
          updateStrategy: "pull_only",
          buildCommand: "npm run build",
          startCommand: "npm start",
        },
      ],
      "PATCH /apps/shop": {
        appId: "shop",
        displayName: "Shop",
        repoRoot: "/shop",
        updateStrategy: "pull_only",
      },
    },
    page: <AppFreshnessSettings onLog={log} />,
    ask: () => press("Clear stored commands"),
    title: 'Clear the stored commands of "shop"?',
    message:
      "The build and start commands shown here are deleted. To switch back later, you have to enter them again. This cannot be undone.",
    button: "Clear",
    acted: "PATCH /apps/shop",
    done: "",
    failed: "disk full",
  },
  {
    place: "zone profile",
    reads: {
      [`setting_get ${PROFILES}`]: { Review: profile },
    },
    page: profilePicker,
    ask: async () => {
      await openProfiles();
      await press("Delete profile");
    },
    title: 'Delete the profile "Review"?',
    message:
      "Its layout, zone names, notes, pins, auto-approve patterns and list of sessions are deleted. Open terminals stay as they are. This cannot be undone.",
    button: "Delete",
    acted: `setting_set ${PROFILES}`,
    done: 'The profile "Review" is deleted.',
    failed: 'The profile "Review" was not deleted: disk full',
  },
  {
    place: "zone profile, overwritten",
    reads: { [`setting_get ${PROFILES}`]: { Review: profile } },
    page: profilePicker,
    ask: () => saveProfileAs("Review"),
    title: 'Overwrite the profile "Review"?',
    message:
      "Its saved layout, zone names, notes, pins, auto-approve patterns and list of sessions are replaced by those of this page now. This cannot be undone.",
    button: "Overwrite",
    acted: `setting_set ${PROFILES}`,
    done: 'The profile "Review" is overwritten.',
    failed: 'The profile "Review" was not saved: disk full',
  },
  {
    place: "playbook lesson",
    reads: {
      get_playbook_entries: [
        { id: "l1", lesson: "Wait for the spinner", severity: "minor", status: "active" },
      ],
    },
    page: <PlaybookPanel />,
    ask: () => press("Delete this lesson"),
    title: 'Delete the lesson "Wait for the spinner"?',
    message:
      "The lesson and its record of how often it helped are deleted. The run it came from stays. This cannot be undone. To keep it without using it, retire it.",
    button: "Delete",
    acted: "delete_playbook_entry",
    done: 'The lesson "Wait for the spinner" is deleted.',
    failed: 'The lesson "Wait for the spinner" was not deleted: disk full',
  },
  {
    place: "terminal workspace",
    before: () =>
      void instanceStorage.setJSON(WORKSPACES, [
        { name: "Morning", layoutId: "quad", sessions: [], savedAt: 1 },
      ]),
    page: (
      <Toasts>
        <ZoneControlPanel />
      </Toasts>
    ),
    ask: async () => {
      await press("Workspaces1");
      await press("Delete workspace");
    },
    title: 'Delete the workspace "Morning"?',
    message:
      "Its saved layout, zone names, notes and pins are deleted. Open terminals stay as they are. This cannot be undone.",
    button: "Delete",
    acted: () => 1 - instanceStorage.getJSON<unknown[]>(WORKSPACES, []).length,
    refuse: storeRefuses("setItem"),
    done: 'The workspace "Morning" is deleted.',
    failed: 'The workspace "Morning" was not deleted: the change could not be saved.',
  },
  {
    place: "draft review note",
    before: () => {
      notesDiscarded = 0;
      noteRefused = false;
    },
    page: (
      <ReviewNotesList
        handle={
          {
            review: {
              status: "ok",
              review: {
                sessionId: "s",
                readHunks: [],
                notes: [{ id: "n1", body: "Rename this", state: "pending", filePath: "a.ts" }],
              },
            },
            changes: { status: "loading", previous: null },
            patchNote: async () => {
              notesDiscarded++;
              if (noteRefused) throw new Error("disk full");
            },
          } as never
        }
      />
    ),
    ask: () => press("discard"),
    title: 'Discard the draft "Rename this"?',
    message: "The note is not sent and no longer shown. This cannot be undone.",
    button: "Discard",
    acted: () => notesDiscarded,
    refuse: () => void (noteRefused = true),
    done: "",
    failed: "discard failed: disk full",
  },
  {
    place: "global prompt template",
    before: () => saveGlobalPromptTemplate("mine"),
    page: (
      <PromptTemplateEditor
        workflowTemplate={null}
        onWorkflowTemplateChange={log}
        hasAgenticSteps
      />
    ),
    ask: async () => {
      if (!container.textContent?.includes("Reset to Default"))
        await act(async () => container.querySelector("button")?.click());
      await press("Reset to Default");
    },
    title: "Reset the global template?",
    message:
      "Your own global template is replaced by the default one, for every workflow without a template of its own. This cannot be undone.",
    button: "Reset",
    acted: () => (isUsingGlobalCustomTemplate() ? 0 : 1),
    refuse: storeRefuses("removeItem"),
    done: "Global template reset to default!",
    failed: "The global template was not reset: disk full",
  },
  {
    place: "transition of a state machine",
    reads: {
      sm_list_configs: [{ id: "m1", name: "Shop" }],
      sm_get_config: {
        id: "m1",
        name: "Shop",
        states: [],
        transitions: [
          {
            id: "tr1",
            name: "Pay",
            from_states: [],
            activate_states: [],
            exit_states: [],
            actions: [],
          },
        ],
      },
    },
    page: <UIBridgeStateMachinePage />,
    ask: () => press("Delete transition"),
    title: 'Delete the transition "Pay"?',
    message: "Its actions are deleted. The states stay. This cannot be undone.",
    button: "Delete",
    acted: "sm_delete_transition",
    done: 'The transition "Pay" is deleted.',
    failed: "Transition not deleted: disk full",
  },
  {
    place: "some runs of the AI output",
    reads: {
      delete_session_checkpoints: { success: true, data: { deleted_count: 1 } },
      clear_ai_output_log: { success: true },
    },
    page: aiTab("a", "b"),
    ask: async () => {
      await manageRuns();
      await act(async () => container.querySelector<HTMLElement>("input[type=checkbox]")?.click());
      await press("Delete (1)");
    },
    title: "Clear the whole AI output log?",
    message:
      "One log holds the output of all runs, so the output of the 1 other run is deleted too, with the checkpoints of the 1 selected run. This cannot be undone.",
    button: "Clear the log",
    acted: "clear_ai_output_log",
    done: "The AI output log is cleared.",
    failed: "The AI output may not be completely deleted: disk full.",
  },
  {
    place: "all runs of the AI output",
    reads: {
      delete_session_checkpoints: { success: true, data: { deleted_count: 1 } },
      clear_ai_output_log: { success: true },
    },
    page: aiTab("a", "b"),
    ask: async () => {
      await manageRuns();
      await press("Select All");
      await press("Delete (2)");
    },
    title: "Delete 2 runs?",
    message: "Output and checkpoints are deleted. This cannot be undone.",
    button: "Delete",
    acted: "clear_ai_output_log",
    done: "2 runs deleted.",
    failed: "The AI output may not be completely deleted: disk full.",
  },
  {
    place: "model gateway",
    reads: {
      get_model_gateway: {
        data: { gateway: { base_url: "https://gw.test" }, state: "declared", valid: true },
      },
    },
    page: <ModelRoutingSection onLog={log} />,
    ask: async () => {
      await type("#model-gateway-base-url", "");
      await press("Save gateway");
    },
    title: "Stop using the model gateway?",
    message:
      "Its address, https://gw.test, is removed, and models are called without it again. Its other settings stay saved and are not used. You can enter the address again here.",
    button: "Stop using it",
    acted: "save_model_gateway",
    done: "The model gateway is no longer used.",
    failed: "Model gateway not saved: disk full",
  },
  {
    place: "scheduled task",
    reads: { "GET /scheduler/tasks": [task] },
    page: <SchedulerTab />,
    ask: () => press("Delete"),
    title: 'Delete the task "nightly build"?',
    message:
      "It will not run again. The record of its past runs is deleted too. If it is running now, that run goes on to its end. This cannot be undone.",
    button: "Delete",
    acted: "DELETE /scheduler/tasks/t1",
    done: 'The task "nightly build" is deleted.',
    failed: "disk full",
  },
  {
    place: "scheduled task that the web console manages",
    reads: { "GET /scheduler/tasks": [{ ...task, managed: { source: "coord" } }] },
    page: <SchedulerTab />,
    ask: () => press("Delete"),
    title: 'Delete the task "nightly build"?',
    message:
      "The web console manages this task: as long as it is turned on there, it is created here again within about a minute. Turn it off there to stop it. The record of its past runs is deleted too. If it is running now, that run goes on to its end. This cannot be undone.",
    button: "Delete",
    acted: "DELETE /scheduler/tasks/t1",
    done: 'The task "nightly build" is deleted.',
    failed: "disk full",
  },
  {
    place: "trigger",
    reads: { "GET /triggers": [{ ...trigger, workflow_id: "wf" }] },
    page: <TriggersTab />,
    ask: () => press("Delete"),
    title: 'Delete the trigger "on push"?',
    message:
      "The workflow and its past runs stay, but this trigger no longer starts it. A run it has already started goes on. The list of when it fired can no longer be opened. This cannot be undone.",
    button: "Delete",
    acted: "DELETE /triggers/g1",
    done: 'Trigger "on push" deleted',
    failed:
      'The trigger "on push" was not deleted: disk full. It may no longer fire until you turn it off and on again.',
  },
  {
    place: "trigger without a workflow",
    reads: { "GET /triggers": [trigger] },
    page: <TriggersTab />,
    ask: () => press("Delete"),
    title: 'Delete the trigger "on push"?',
    message:
      "It no longer starts anything. A run it has already started goes on. The list of when it fired can no longer be opened. This cannot be undone.",
    button: "Delete",
    acted: "DELETE /triggers/g1",
    done: 'Trigger "on push" deleted',
    failed: 'The trigger "on push" was not deleted: disk full.',
  },
  {
    place: "process",
    reads: {
      get_managed_processes: [{ id: "p1", name: "web server", state: "stopped" }],
      get_process_configs: [],
    },
    page: <ProcessManagerTab />,
    ask: () => press("Delete"),
    title: 'Delete the process "web server"?',
    message:
      "Its command, its settings and the output shown here are removed from Qontinui. Your files stay. If it has been started in the meantime, nothing is deleted: stop it first. This cannot be undone.",
    button: "Delete",
    acted: "delete_process_config",
    done: 'The process "web server" is deleted.',
    failed: 'The process "web server" was not deleted: disk full',
  },
  {
    place: "finding category",
    before: () => void ownCategory("typo", "Typos"),
    page: <CategoryManager />,
    ask: () => press("Delete category"),
    title: 'Delete the category "Typos"?',
    message:
      'Its findings stay, but they show only its ID, "typo", without its name, color and icon. Your other categories stay. This cannot be undone.',
    button: "Delete",
    acted: () => 1 - ownCategories(),
    refuse: storeRefuses("setItem"),
    done: 'The category "Typos" is deleted.',
    failed: 'The category "Typos" was not deleted: the change could not be saved',
  },
  {
    place: "all finding categories, one own",
    before: () => void ownCategory("typo", "Typos"),
    page: <CategoryManager />,
    ask: () => press("Reset to defaults"),
    title: "Reset all categories?",
    message:
      "Your own category is deleted; its findings stay and show only its ID. The built-in categories stay, in their original order, and hidden ones are shown again. This cannot be undone.",
    button: "Reset",
    acted: () => 1 - ownCategories(),
    refuse: storeRefuses("removeItem"),
    done: "The categories are reset.",
    failed: "The categories were not reset: disk full",
  },
  {
    place: "dataset item",
    reads: {
      "GET /api/v1/evaluation/datasets": [{ id: "d1", name: "Sums", item_count: 1, version: 1 }],
      "GET /api/v1/evaluation/datasets/d1/items": [
        { id: "i1", input: "What is 2+2?", expected_output: "4" },
      ],
    },
    page: <EvaluationDashboard />,
    ask: async () => {
      const row = [...container.querySelectorAll<HTMLElement>("*")].find(
        (el) => el.children.length === 0 && el.textContent === "Sums",
      );
      await act(async () => row?.click());
      await settle();
      await press("Delete item");
    },
    title: 'Delete the item "What is 2+2?" of "Sums"?',
    message:
      "Its results in past experiments are deleted too. The other items stay. This cannot be undone.",
    button: "Delete",
    acted: "DELETE /api/v1/evaluation/datasets/items/i1",
    done: 'The item "What is 2+2?" of "Sums" is deleted.',
    failed: 'The item "What is 2+2?" of "Sums" was not deleted: ',
  },
  {
    place: "test image",
    reads: {
      "GET /image-quality-tests/manifest": { images: [{ file: "good/a.png", description: "" }] },
    },
    page: <ImageQualityTestsPage />,
    ask: () => press("Delete image"),
    title: 'Delete the image "good/a.png"?',
    message:
      "Its file and its entry in the list, with the description and the expected values, are deleted. The other images stay. This cannot be undone.",
    button: "Delete",
    acted: "DELETE /image-quality-tests/image/good/a.png",
    done: 'The image "good/a.png" is deleted.',
    failed: 'The image "good/a.png" was not deleted, or only in part: disk full.',
  },
  {
    place: "wrapper",
    reads: { "GET /wrappers": [wrapper] },
    page: <InstalledTab onOpenWrapper={log} highlightedWrapperId={null} />,
    ask: async () => {
      await press("Wrapper actions");
      await press("Uninstall");
    },
    title: 'Uninstall "Figma"?',
    message:
      "If it is running, it is stopped. Its stored credentials are deleted too. You can install it again, and then you have to enter them again.",
    button: "Uninstall",
    acted: "DELETE /wrappers/w1",
    done: '"Figma" is uninstalled.',
    failed: '"Figma" was not uninstalled: ',
  },
  {
    place: "credential the wrapper needs",
    reads: { "GET /wrappers/w1/credentials": [credential] },
    page: settingsTab(true),
    ask: () => press("Clear credential"),
    title: 'Clear the credential "FIGMA_KEY"?',
    message:
      '"Figma" needs it and may not work until you enter a new one. If it is running now, it keeps the old one until it is restarted. Qontinui cannot show you the old one. This cannot be undone.',
    button: "Clear",
    acted: "DELETE /wrappers/w1/credentials/FIGMA_KEY",
    done: 'The credential "FIGMA_KEY" is cleared.',
    failed: 'The credential "FIGMA_KEY" was not cleared: ',
  },
  {
    place: "credential the wrapper can do without",
    reads: { "GET /wrappers/w1/credentials": [credential] },
    page: settingsTab(false),
    ask: () => press("Clear credential"),
    title: 'Clear the credential "FIGMA_KEY"?',
    message:
      '"Figma" goes on without it. If it is running now, it keeps the old one until it is restarted. Qontinui cannot show you the old one. This cannot be undone.',
    button: "Clear",
    acted: "DELETE /wrappers/w1/credentials/FIGMA_KEY",
    done: 'The credential "FIGMA_KEY" is cleared.',
    failed: 'The credential "FIGMA_KEY" was not cleared: ',
  },
  {
    place: "web console connection",
    reads: { get_web_integration_status: WEB_ON },
    page: <WebIntegrationSettings onLog={log} />,
    ask: async () => {
      await press("Toggle web integration");
      expect(byId("confirm-action"), "the switch alone asks nothing").toBeNull();
      await press("Save");
    },
    title: "Disconnect this computer from the web console?",
    message:
      "The web console can no longer reach this computer or send it work over this connection. Work that is already running goes on. You can connect it again here at any time.",
    button: "Disconnect",
    acted: "save_web_integration_settings",
    done: "This computer is disconnected from the web console.",
    failed: "The settings were not saved: disk full",
  },
  {
    place: "prompt snippet",
    reads: {
      "GET /prompt-snippets": [
        { id: "s1", name: "Greeting", content: "Hi", category: "", tags: [] },
      ],
    },
    page: <PromptSnippetBuilderTab />,
    ask: async () => {
      await press("GreetingHi...");
      await press("Delete");
    },
    title: 'Delete the snippet "Greeting"?',
    message:
      "Text you already inserted from it stays, and so do your other snippets. This cannot be undone.",
    button: "Delete",
    acted: "DELETE /prompt-snippets/s1",
    done: 'The snippet "Greeting" is deleted.',
    failed: 'The snippet "Greeting" was not deleted: disk full',
  },
  {
    place: "own context",
    reads: { "GET /contexts": [context] },
    page: <ContextList />,
    ask: async () => {
      await openContextMenu();
      await press("Delete");
    },
    title: 'Delete the context "House style"?',
    message: "New AI tasks no longer get it. Your other contexts stay. This cannot be undone.",
    button: "Delete",
    acted: "DELETE /contexts/user/c1",
    done: 'The context "House style" is deleted.',
    failed: "disk full",
  },
  {
    place: "project context with a copy in the web console",
    reads: { "GET /contexts": [{ ...context, scope: "project", webSyncStatus: "synced" }] },
    page: <ContextList />,
    ask: async () => {
      await openContextMenu();
      await press("Delete");
    },
    title: 'Delete the context "House style"?',
    message:
      "It is removed from the loaded config file. New AI tasks no longer get it. Your other contexts stay. Its copy in the web console stays. This cannot be undone.",
    button: "Delete",
    acted: "DELETE /contexts/project/c1",
    done: 'The context "House style" is deleted.',
    failed: "disk full",
  },
  {
    place: "element descriptions",
    reads: { get_ai_settings: { success: true, data: { provider: "claude" } } },
    before: () =>
      ElementDescriptionService.saveDescription(PAGE, "Cart", {
        elementId: "buy",
        description: "Buys",
        purpose: "",
        aliases: [],
        suggestedActions: [],
        source: "ai",
        generatedAt: 1,
      } as never),
    page: (
      <ElementDescriptionPanel
        elements={[element]}
        selectedElement={null}
        pageContext={{ url: PAGE, title: "Cart", elements: [element], timestamp: 1 }}
        onSelectElement={log}
      />
    ),
    ask: async () => {
      const section = [...container.querySelectorAll("button")].find((b) =>
        b.textContent?.startsWith("Bulk Actions & Storage"),
      );
      await act(async () => section?.click());
      const bin = container.querySelector<HTMLButtonElement>("button.text-destructive");
      await act(async () => bin?.click());
    },
    title: 'Delete the descriptions of "Cart"?',
    message:
      "The saved descriptions of this page are deleted, those written by AI too. Automatic ones are made again. Descriptions of other pages stay. This cannot be undone; Export saves a copy first.",
    button: "Delete",
    acted: () => 1 - savedDescriptions(),
    refuse: storeRefuses("setItem"),
    done: 'The descriptions of "Cart" are deleted.',
    failed: 'The descriptions of "Cart" were not deleted: the change could not be saved.',
  },
];

/** The card's menu button has an icon and no name; it is the last one. */
async function openContextMenu(): Promise<void> {
  const menu = container.querySelector(".lucide-ellipsis-vertical")?.closest("button");
  if (!menu) throw new Error(`no menu: ${container.innerHTML.slice(0, 400)}`);
  await act(async () => menu.click());
}

beforeEach(() => {
  runner.reads = {};
  runner.refuses.clear();
  runner.calls = [];
  localStorage.clear();
  vi.spyOn(console, "error").mockImplementation(() => {});
  vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(typeof input === "string" ? input : input.toString());
    const key = `${init?.method ?? "GET"} ${url.pathname}`;
    runner.calls.push({ name: key });
    return runner.refuses.has(key)
      ? new Response(JSON.stringify({ success: false, error: "disk full" }), { status: 500 })
      : new Response(
          // The evaluation routes answer with the bare value, the others with an envelope.
          JSON.stringify(
            url.pathname.startsWith("/api/v1/evaluation/")
              ? (runner.reads[key] ?? [])
              : url.pathname === "/apps"
                ? { ok: true, apps: runner.reads[key] }
                : { success: true, data: runner.reads[key] ?? null },
          ),
        );
  });
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
});
afterEach(async () => {
  // A question outlives its page; answer it, or the next test meets it.
  await act(async () => byId("confirm-action.cancel")?.click());
  await act(async () => root.unmount());
  container.remove();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe.each(PLACES)("$place", (p) => {
  const acted = () => (typeof p.acted === "string" ? called(p.acted) : p.acted());

  async function open(): Promise<void> {
    runner.reads = { ...p.reads };
    p.before?.();
    await show(p.page);
    await p.ask();
    expect(byId("confirm-action")).not.toBeNull();
  }

  it("says what is lost and what stays, and waits for the answer", async () => {
    await open();
    expect(byId("confirm-action")?.querySelector("h3")?.textContent).toBe(p.title);
    expect(byId("confirm-action")?.textContent).toContain(p.message);
    expect(byId("confirm-action.confirm")?.textContent).toBe(p.button);
    expect(acted()).toBe(0);
  });

  it("does nothing after Cancel", async () => {
    await open();
    await act(async () => byId("confirm-action.cancel")?.click());
    await settle();
    expect(byId("confirm-action")).toBeNull();
    expect(acted()).toBe(0);
  });

  it("acts once after the answer and says so on the page", async () => {
    await open();
    await act(async () => byId("confirm-action.confirm")?.click());
    await settle();
    expect(acted()).toBe(1);
    expect(container.textContent).toContain(p.done);
  });

  it("says on the page that it failed", async () => {
    await open();
    if (typeof p.acted === "string") runner.refuses.add(p.acted);
    p.refuse?.();
    await act(async () => byId("confirm-action.confirm")?.click());
    await settle();
    expect(container.textContent).toContain(p.failed);
    if (p.done) expect(container.textContent).not.toContain(p.done);
  });
});

describe("what one row cannot show", () => {
  it("asks before a saved view is deleted, and not before Cancel", async () => {
    const deleted: string[] = [];
    await show(
      <SessionQueryBar
        query=""
        onQueryChange={log}
        parsed={parseQuery("")}
        chipCounts={chipCounts([], { now: 0 })}
        accounts={[]}
        groups={[]}
        savedViews={[{ name: "Triage", query: "is:needs-you", savedAt: 0 }]}
        onSaveView={log}
        onDeleteView={(name) => deleted.push(name)}
      />,
    );
    const bin = container.querySelector<HTMLElement>('[aria-label*="Delete"],[title*="Delete"]');
    await act(async () => bin?.click());
    expect(byId("confirm-action")?.textContent).toContain('Delete the view "Triage"?');
    expect(byId("confirm-action")?.textContent).toContain(
      "Its filter, is:needs-you, is no longer saved. The sessions it shows stay. This cannot be undone.",
    );
    await act(async () => byId("confirm-action.cancel")?.click());
    await settle();
    expect(deleted).toEqual([]);
    await act(async () => bin?.click());
    await act(async () => byId("confirm-action.confirm")?.click());
    await settle();
    expect(deleted).toEqual(["Triage"]);
  });

  it("clears the findings only after the answer", async () => {
    const clear = vi.spyOn(findingsTracker, "clearAll");
    const all = vi
      .spyOn(findingsTracker, "getAllFindings")
      .mockReturnValue([
        { id: "f1", title: "Typo", severity: "low", status: "detected", categoryId: "x" } as never,
      ]);
    await show(
      <ExecutionReport
        report={null}
        onAnalyzeFinding={log}
        onResolveFinding={log}
        onProvideInput={log}
        onDismissFinding={log}
        onContinue={log}
      />,
    );
    await press("Clear all findings");
    expect(byId("confirm-action")?.textContent).toContain(
      "The findings of every run are removed from this list, not only those shown now. Findings stored with their runs stay, and may then be shown here instead. This cannot be undone.",
    );
    expect(clear).not.toHaveBeenCalled();
    expect(container.textContent).toContain("Typo");
    all.mockReturnValue([]);
    await act(async () => byId("confirm-action.confirm")?.click());
    await settle();
    expect(clear).toHaveBeenCalledOnce();
    expect(container.textContent).not.toContain("Typo");
  });

  it("shows the findings stored with their runs once the list is cleared", async () => {
    const live = { id: "f1", title: "Typo", severity: "low", status: "detected", categoryId: "x" };
    runner.reads = {
      "GET /findings": { items: [{ ...live, id: "f2", title: "Stored" }], page: 1, limit: 50 },
    };
    const all = vi.spyOn(findingsTracker, "getAllFindings").mockReturnValue([live as never]);
    await show(
      <ExecutionReport
        report={null}
        onAnalyzeFinding={log}
        onResolveFinding={log}
        onProvideInput={log}
        onDismissFinding={log}
        onContinue={log}
      />,
    );
    expect(container.textContent).not.toContain("Stored");
    await press("Clear all findings");
    all.mockReturnValue([]);
    await act(async () => byId("confirm-action.confirm")?.click());
    await settle();
    expect(container.textContent).not.toContain("Typo");
    expect(container.textContent).toContain("Stored");
  });

  it("keeps the profiles another window saved while the question was open", async () => {
    runner.reads = { [`setting_get ${PROFILES}`]: { Review: profile } };
    await show(profilePicker);
    await openProfiles();
    await press("Delete profile");
    runner.reads[`setting_get ${PROFILES}`] = { Review: profile, Later: profile };
    await act(async () => byId("confirm-action.confirm")?.click());
    await settle();
    expect(called(`setting_set ${PROFILES}`)).toBe(1);
    expect(storedProfiles()).toEqual(["Later"]);
  });

  it("deletes no profile when the profiles cannot be read again", async () => {
    runner.reads = { [`setting_get ${PROFILES}`]: { Review: profile } };
    await show(profilePicker);
    await openProfiles();
    await press("Delete profile");
    runner.refuses.add(`setting_get ${PROFILES}`);
    await act(async () => byId("confirm-action.confirm")?.click());
    await settle();
    expect(called(`setting_set ${PROFILES}`)).toBe(0);
    expect(container.textContent).toContain('The profile "Review" was not deleted: disk full');
  });

  it("saves a profile with a new name without a question, beside the others", async () => {
    runner.reads = { [`setting_get ${PROFILES}`]: { Review: profile } };
    await show(profilePicker);
    await saveProfileAs("Second");
    expect(byId("confirm-action")).toBeNull();
    expect(storedProfiles()).toEqual(["Review", "Second"]);
    expect(container.textContent).toContain('The profile "Second" is saved.');
  });

  it("asks before the workflow queue is cleared", async () => {
    const queued = (n: number) => ({
      queueId: `q${n}`,
      position: n,
      workflow: { id: `w${n}`, name: `Flow ${n}`, stats: {} },
    });
    const stored = () => instanceStorage.getJSON<unknown[]>("qontinui-workflow-queue", []).length;
    instanceStorage.setJSON("qontinui-workflow-queue", [queued(0), queued(1)]);
    await show(<WorkflowQueueTab onNavigateToActive={log} />);
    await press("Clear");
    expect(byId("confirm-action")?.querySelector("h3")?.textContent).toBe("Clear the queue?");
    expect(byId("confirm-action")?.textContent).toContain(
      "Its 2 workflows are removed from the queue, and their order is lost. They stay in the library, where you can add them again.",
    );
    await act(async () => byId("confirm-action.cancel")?.click());
    await settle();
    expect(stored()).toBe(2);
    await press("Clear");
    await act(async () => byId("confirm-action.confirm")?.click());
    await settle();
    expect(stored()).toBe(0);
    expect(container.textContent).toContain("Queue: 0 workflows");
  });

  it("names what an uninstall left behind", async () => {
    runner.reads = {
      "GET /wrappers": [wrapper],
      "DELETE /wrappers/w1": { credentialsLeft: ["FIGMA_KEY", "OTHER"], stopError: null },
    };
    await show(<InstalledTab onOpenWrapper={log} highlightedWrapperId={null} />);
    await press("Wrapper actions");
    await press("Uninstall");
    await act(async () => byId("confirm-action.confirm")?.click());
    await settle();
    expect(container.textContent).toContain(
      '"Figma" is uninstalled, but not completely. These credentials could not be deleted and may still be stored: FIGMA_KEY, OTHER.',
    );
  });

  it("says that a gateway is stored although its record could not be updated", async () => {
    runner.reads = {
      get_model_gateway: {
        data: { gateway: { base_url: "https://gw.test" }, state: "declared", valid: true },
      },
      save_model_gateway: { success: true, data: { marker_error: "disk full" } },
    };
    await show(<ModelRoutingSection onLog={log} />);
    await press("Save gateway");
    expect(container.textContent).toContain(
      "Model gateway saved and in use, but the runner's own record of it could not be updated: disk full",
    );
    expect(container.textContent).not.toContain("Model gateway not saved");
    await type("#model-gateway-base-url", "");
    await press("Save gateway");
    await act(async () => byId("confirm-action.confirm")?.click());
    await settle();
    expect(container.textContent).toContain(
      "The gateway's address is removed, but the runner's own record of it could not be deleted: disk full.",
    );
  });

  it.each([
    [0, "You have no categories of your own. The built-in categories stay"],
    [2, "Your 2 own categories are deleted; their findings stay and show only the ID. "],
  ])("counts %i own categories", async (count, words) => {
    for (let i = 0; i < count; i++) ownCategory(`own_${i}`, `Own ${i}`);
    await show(<CategoryManager />);
    await press("Reset to defaults");
    expect(byId("confirm-action")?.textContent).toContain(words);
  });

  it("leaves the switch of the web console off, and unsaved, after Cancel", async () => {
    runner.reads = { get_web_integration_status: WEB_ON };
    await show(<WebIntegrationSettings onLog={log} />);
    await press("Toggle web integration");
    await press("Save");
    await act(async () => byId("confirm-action.cancel")?.click());
    const toggle = container.querySelector('[aria-label="Toggle web integration"]');
    expect(toggle?.getAttribute("aria-pressed")).toBe("false");
    await press("Save");
    expect(byId("confirm-action"), "Save is still there and asks again").not.toBeNull();
  });

  it("names a gateway whose address is unknown without inventing one", async () => {
    runner.reads = { get_model_gateway: { data: { gateway: {}, state: "unknown", marker: {} } } };
    await show(<ModelRoutingSection onLog={log} />);
    await press("Save gateway");
    expect(byId("confirm-action")?.textContent).toContain("Its address is removed, and models");
  });

  it("says when a process is off the list but still saved", async () => {
    runner.reads = {
      get_managed_processes: [{ id: "p1", name: "web server", state: "stopped" }],
      get_process_configs: [],
    };
    await show(<ProcessManagerTab />);
    await press("Delete");
    runner.refuses.add("delete_process_config");
    runner.reads.get_managed_processes = [];
    await act(async () => byId("confirm-action.confirm")?.click());
    await settle();
    expect(container.textContent).toContain(
      "its settings are still saved and it comes back when Qontinui restarts: disk full",
    );
  });

  it("opens Chrome for testing without a question, and says what stays", async () => {
    const page = (
      <DisplayModeSelect
        form={{ displayMode: "connect_existing" } as never}
        dispatch={log}
        onLog={log}
      />
    );
    await show(page);
    expect(container.textContent).toContain("Your open Chrome windows stay as they are.");
    runner.refuses.add("POST /launch-debug-chrome");
    await press("Open Chrome with Debug Port");
    expect(byId("confirm-action")).toBeNull();
    expect(called("POST /launch-debug-chrome")).toBe(1);
    expect(container.textContent).toContain("Chrome was not opened: disk full");
  });
});
