Lane `qontinui/qontinui-runner/auto-7` batch 1: 1 released plan range(s), rebased onto `main` b8b0345924de.

Plan: 2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed phases: 4

## Per-plan review (D7)

| Plan | Commits (by trailer, after rebase) | Review finding id | Verification banner | Released |
|---|---|---|---|---|
| `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | 3 commit(s) carrying `Plan: 2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `review-arm:e49ffe09-899f-4467-a329-67cfc0264546@4924ce204c5ad734db5d661d51be56451a81a596` | `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=8 tests_ran=21925 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=236` | 2026-12-29T17:15:05Z at `3ed20ae5a885` |

## Rebase proof (D4 step 2)

The closer rebased the batch by hand. Every commit is still there, in order, with its author and message. These changed, and were reviewed as `review-arm:bd8d7667-b9d8-4dff-b029-1539194527c6@d5209d2f0a2743cf10d9705b87f38521185e2169`:

- fix: artifact saves persist, and a refused UI Bridge request is not a success
- fix: raise the react-ui-bridge template's @qontinui/ui-bridge pin to 0.94.0

Every difference from a plain rebase, and the test that would fail if it were wrong (all texts and answers: `refs/lanes/auto-7/resolved/1`):

| Item | Kind | Plan | File | Commit | Test |
|---|---|---|---|---|---|
| `9eff393d70bd6bda` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `package.json` | `398f68b6e0b9` | none: the literal ^0.94.0 is asserted nowhere; src-tauri/src/commands/new_project_templates.rs::template_ui_bridge_pins_are_not_below_the_runners_own only holds |
| `b9ef480ba05d5c1f` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src-tauri/src/mcp/ui_bridge/elements.rs` | `398f68b6e0b9` | none: a comment; the list below it is held by src-tauri/src/mcp/ui_bridge/elements.rs: is_builtin_action_tests::supported_action_names_are_the_sdk_verbs |
| `72b8375ec1181854` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src-tauri/src/mcp/ui_bridge/elements.rs` | `398f68b6e0b9` | src-tauri/src/mcp/ui_bridge/elements.rs: is_builtin_action_tests::supported_action_names_are_the_sdk_verbs |
| `b639b91601cde2dd` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src-tauri/src/mcp/ui_bridge/elements.rs` | `398f68b6e0b9` | none: a comment; the literal below it is compared by src-tauri/src/mcp/ui_bridge/elements.rs: is_builtin_action_tests::supported_action_names_are_the_sdk_verbs |
| `64c74009ced3a0d0` | outside | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/changeTrackingHandler.test.ts` | `398f68b6e0b9` | src/hooks/changeTrackingHandler.test.ts: get_element_history finds and keeps an element past the cut |
| `02a59501694cbd4c` | outside | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/changeTrackingHandler.test.ts` | `398f68b6e0b9` | src/hooks/changeTrackingHandler.test.ts: get_element_history finds and keeps an element past the cut |
| `4c70135eaa03be55` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/changeTrackingHandler.test.ts` | `398f68b6e0b9` | src/hooks/changeTrackingHandler.test.ts: get_element_history returns BufferedChange entries that mention the element id |
| `2321bde71c24d03d` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/changeTrackingHandler.ts` | `398f68b6e0b9` | src/hooks/changeTrackingHandler.test.ts: get_changes_since answers it cut, counted and summarized |
| `9393631887a320da` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/changeTrackingHandler.ts` | `398f68b6e0b9` | src/hooks/changeTrackingHandler.test.ts: get_element_history finds and keeps an element past the cut |
| `81d206c9ee21b0bf` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/changeTrackingHandler.ts` | `398f68b6e0b9` | src/hooks/changeTrackingHandler.test.ts: get_changes_since answers it cut, counted and summarized |
| `aa7ffbac7786de8a` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/changeTrackingHandler.ts` | `398f68b6e0b9` | src/hooks/changeTrackingHandler.test.ts: get_element_history finds and keeps an element past the cut |
| `1da8d257339b49a7` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/ui-bridge-events/textActionRequests.ts` | `398f68b6e0b9` | none: a comment; the behaviour is held by src/hooks/ui-bridge-events/textActionRequests.dom.test.ts: answers why on both doors, clicking nothing |
| `8dd346ad2bd617a1` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/ui-bridge-events/textActionRequests.ts` | `398f68b6e0b9` | src/hooks/ui-bridge-events/textActionRequests.dom.test.ts: answers why on both doors, clicking nothing |
| `04de31522ea44690` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/ui-bridge-events/textActionRequests.ts` | `398f68b6e0b9` | none: a type only, checked by tsc; the await is held by src/hooks/ui-bridge-events/textActionRequests.dom.test.ts: clicks a plain element and echoes its text |
| `956ae2f72485bd92` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/hooks/ui-bridge-events/textActionRequests.ts` | `398f68b6e0b9` | none: a type only, checked by tsc; the await is held by src/hooks/ui-bridge-events/textActionRequests.dom.test.ts: clicks the indexed match for a valid index |
| `30962f9a66aedd45` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/lib/ui-bridge/servedActions.0.46.json` | `398f68b6e0b9` | none: a _comment string; the lists are measured by src/lib/ui-bridge/autoRegisterVerbs.dom.test.tsx: serves the 0.46 text-input verbs, setValue and sendKeys amo |
| `5efbf4401b398695` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src/types/browserErrors.ts` | `398f68b6e0b9` | none: types without a user; tsc would notice a remaining use and is clean at 592761fd7 |
| `182c8d48011b48a9` | conflict | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `src-tauri/src/commands/new_project_templates/react-ui-bridge/package.json.tmpl` | `8a3a5fd49109` | src-tauri/src/commands/new_project_templates.rs::template_ui_bridge_pins_are_not_below_the_runners_own |
| `ca6134d4a1cbfb85` | generated | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `pnpm-lock.yaml` | `398f68b6e0b9` | regenerated |
| `da671f6a6bdd262f` | generated | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `pnpm-lock.yaml` | `398f68b6e0b9` | regenerated |
| `d0904dffaf81a466` | generated | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `pnpm-lock.yaml` | `398f68b6e0b9` | regenerated |
| `8d87af1c7eea17c8` | generated | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `pnpm-lock.yaml` | `398f68b6e0b9` | regenerated |
| `d75538cf11d677a5` | generated | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `pnpm-lock.yaml` | `398f68b6e0b9` | regenerated |
| `bebfd8ee16bb2f6f` | generated | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `pnpm-lock.yaml` | `398f68b6e0b9` | regenerated |
| `f4310863c9369a69` | generated | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `pnpm-lock.yaml` | `398f68b6e0b9` | regenerated |
| `4716a033331b1bee` | generated | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `pnpm-lock.yaml` | `398f68b6e0b9` | regenerated |
| `d2bf6e276162fe5c` | generated | `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed` | `pnpm-lock.yaml` | `398f68b6e0b9` | regenerated |

Full verification of this tree: `Tests  7872 passed (7872); test result: ok. 1453 passed; 0 failed; 0 ignored; 0 measured; 18335 filtered out; finished in 354.01s`

`git range-diff 4101fb1305cc..ef9d8c14ff4e b8b0345924de..d5209d2f0a27`:

```
1:  e7f6f4a9a ! 1:  398f68b6e fix: artifact saves persist, and a refused UI Bridge request is not a success
    @@ Commit message
         Session-Id: e49ffe09-899f-4467-a329-67cfc0264546
         Session-Name: resume-unit-dcdc9e34-phase-4-e950f398
         Rebased-By: 133581b6-3dee-49b1-a0ab-90d4a10aa4d3
    +    Rebased-By: bd8d7667-b9d8-4dff-b029-1539194527c6
     
      ## package.json ##
     @@
          "@qontinui/design-tokens": "^1.0.0",
          "@qontinui/navigation": "^0.4.0",
          "@qontinui/shared-types": "^0.6.0",
    --    "@qontinui/ui-bridge": "^0.88.0",
    +-    "@qontinui/ui-bridge": "^0.91.0",
     +    "@qontinui/ui-bridge": "^0.94.0",
          "@qontinui/ui-bridge-auto": "^0.2.0",
          "@qontinui/workflow-ui": "^0.2.0",
    @@ pnpm-lock.yaml: importers:
              version: 1.0.0(tailwindcss@4.2.4)
            '@qontinui/navigation':
              specifier: ^0.4.0
    --        version: 0.4.0(@qontinui/ui-bridge@0.88.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2))(react@19.2.5)
    +-        version: 0.4.0(@qontinui/ui-bridge@0.91.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2))(react@19.2.5)
     +        version: 0.4.0(@qontinui/ui-bridge@0.94.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2))(react@19.2.5)
            '@qontinui/shared-types':
              specifier: ^0.6.0
              version: 0.6.0
            '@qontinui/ui-bridge':
    --        specifier: ^0.88.0
    --        version: 0.88.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2)
    +-        specifier: ^0.91.0
    +-        version: 0.91.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2)
     +        specifier: ^0.94.0
     +        version: 0.94.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2)
            '@qontinui/ui-bridge-auto':
              specifier: ^0.2.0
    --        version: 0.2.0(@qontinui/ui-bridge@0.88.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2))
    +-        version: 0.2.0(@qontinui/ui-bridge@0.91.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2))
     +        version: 0.2.0(@qontinui/ui-bridge@0.94.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2))
            '@qontinui/workflow-ui':
              specifier: ^0.2.0
    @@ pnpm-lock.yaml: packages:
          peerDependencies:
            eslint: ^8.0.0 || ^9.0.0 || ^10.0.0
      
    --  '@qontinui/ui-bridge@0.88.0':
    --    resolution: {integrity: sha512-VN60BVEBH9q46N3lUxCTkrW8fJ0bFJ9cUpByQSmsCXbuaOdiif7RTJjiEYcZflgWnGciDRlbxox3GsudiH2pXw==}
    +-  '@qontinui/ui-bridge@0.91.0':
    +-    resolution: {integrity: sha512-nuMYKMqOpJUxFikpf+PvIEZOTJbLs8YFI0O0dT39lR3c01yT9Uoqn4yrH5Eq8Jbiu0o8RChfhT96ruq48wVGxw==}
     +  '@qontinui/ui-bridge@0.94.0':
     +    resolution: {integrity: sha512-a4fjbNNm3G/aAf/6UKWJuno688txY4yvqUOUuN2EOQq30YQLW5gEPBZGcXT8GYVO6kqBSA9yCKm8GkKE1QlrYA==}
          hasBin: true
    @@ pnpm-lock.yaml: snapshots:
          optionalDependencies:
            tailwindcss: 4.2.4
      
    --  '@qontinui/navigation@0.4.0(@qontinui/ui-bridge@0.88.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2))(react@19.2.5)':
    +-  '@qontinui/navigation@0.4.0(@qontinui/ui-bridge@0.91.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2))(react@19.2.5)':
     +  '@qontinui/navigation@0.4.0(@qontinui/ui-bridge@0.94.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2))(react@19.2.5)':
          optionalDependencies:
    --      '@qontinui/ui-bridge': 0.88.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2)
    +-      '@qontinui/ui-bridge': 0.91.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2)
     +      '@qontinui/ui-bridge': 0.94.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2)
            react: 19.2.5
      
        '@qontinui/shared-types@0.6.0': {}
      
    --  '@qontinui/ui-bridge-auto@0.2.0(@qontinui/ui-bridge@0.88.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2))':
    +-  '@qontinui/ui-bridge-auto@0.2.0(@qontinui/ui-bridge@0.91.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2))':
     +  '@qontinui/ui-bridge-auto@0.2.0(@qontinui/ui-bridge@0.94.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2))':
          dependencies:
            '@qontinui/shared-types': 0.6.0
    --      '@qontinui/ui-bridge': 0.88.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2)
    +-      '@qontinui/ui-bridge': 0.91.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2)
     +      '@qontinui/ui-bridge': 0.94.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2)
            ts-morph: 27.0.2
      
    @@ pnpm-lock.yaml: snapshots:
            - supports-color
            - typescript
      
    --  '@qontinui/ui-bridge@0.88.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2)':
    +-  '@qontinui/ui-bridge@0.91.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2)':
     +  '@qontinui/ui-bridge@0.94.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2)':
          dependencies:
            dom-accessibility-api: 0.5.16
    @@ src-tauri/src/mcp/ui_bridge/capabilities.rs: pub fn route_entries() -> &'static
     
      ## src-tauri/src/mcp/ui_bridge/elements.rs ##
     @@ src-tauri/src/mcp/ui_bridge/elements.rs: pub async fn ui_bridge_batch_actions_handler(
    - /// for autonomous loops (verified empirically 2026-05-21 with
    - /// `action:"press"`).
      ///
    --/// Exactly the SDK's built-in verbs, in its order: `SUPPORTED_ACTIONS` in
    --/// `@qontinui/ui-bridge` `packages/ui-bridge/src/control/action-executor.ts`
    --/// (0.46.0, ui-bridge `9f373a12`), which the SDK checks with an exact
    -+/// Exactly the SDK's built-in verbs, in its order: `BUILT_IN_ACTION_VERBS` in
    -+/// `@qontinui/ui-bridge` `packages/ui-bridge/src/core/action-verbs.ts`
    + /// Exactly the SDK's built-in verbs, in its order: `BUILT_IN_ACTION_VERBS` in
    + /// `@qontinui/ui-bridge` `packages/ui-bridge/src/core/action-verbs.ts`
    +-/// (0.91.0, ui-bridge `a07bb172`), which the SDK checks with an exact
     +/// (0.94.0, ui-bridge `25f5bbf2`), which the SDK checks with an exact
      /// `Set.has` before dispatching anything. This is also the `allowedActions`
      /// list the shape-error hints serve (`types.rs`, `page.rs`), so every name in
    @@ src-tauri/src/mcp/ui_bridge/elements.rs: pub(crate) const SUPPORTED_ACTION_NAMES
          "submit",
          "reset",
          "autocomplete",
    +-    // Attach files to a file input or a drop target. Added SDK-side after
    +-    // 0.88.0; forwarded as-is. A write verb (`recovery_executor::WRITE_ACTIONS`).
     +    // Hand the page files as bytes: set on an `<input type="file">`, dropped on
    -+    // any other element.
    -+    "setFiles",
    ++    // any other element. A write verb (`recovery_executor::WRITE_ACTIONS`).
    +     "setFiles",
      ];
      
    - /// Spellings callers send that are NOT SDK verbs, each with the verb it means.
     @@ src-tauri/src/mcp/ui_bridge/elements.rs: pub(crate) fn as_action_failure(
      
          match result {
    @@ src-tauri/src/mcp/ui_bridge/elements.rs: async fn ui_bridge_click_by_text_handle
              ));
          }
     @@ src-tauri/src/mcp/ui_bridge/elements.rs: mod is_builtin_action_tests {
    -     //! gate's, tested in `action_vocabulary`.
    -     use super::{is_builtin_action, SUPPORTED_ACTION_ALIASES, SUPPORTED_ACTION_NAMES};
      
    --    /// `SUPPORTED_ACTIONS` in `@qontinui/ui-bridge`
    --    /// `packages/ui-bridge/src/control/action-executor.ts` at ui-bridge
    --    /// `9f373a12` (0.46.0), in its order — the verbs the SDK accepts, checked
    -+    /// `BUILT_IN_ACTION_VERBS` in `@qontinui/ui-bridge`
    -+    /// `packages/ui-bridge/src/core/action-verbs.ts` at ui-bridge
    +     /// `BUILT_IN_ACTION_VERBS` in `@qontinui/ui-bridge`
    +     /// `packages/ui-bridge/src/core/action-verbs.ts` at ui-bridge
    +-    /// `a07bb172` (0.91.0), in its order — the verbs the SDK accepts, checked
     +    /// `25f5bbf2` (0.94.0), in its order — the verbs the SDK accepts, checked
          /// with an exact `Set.has` before any dispatch. A literal, so a change on
          /// either side fails here rather than passing a tautology.
    @@ src-tauri/src/mcp/ui_bridge/elements.rs: mod is_builtin_action_tests {
              "hoverClick",
              "doubleClick",
     @@ src-tauri/src/mcp/ui_bridge/elements.rs: mod is_builtin_action_tests {
    -         "submit",
    -         "reset",
    -         "autocomplete",
    -+        "setFiles",
    -     ];
    - 
    -     #[test]
          fn supported_action_names_are_the_sdk_verbs() {
              // The `allowedActions` hint serves this list, so it must name exactly
              // what the SDK performs: no alias it refuses, no verb it is missing.
    @@ src/components/ui-bridge/ActionExecutorView.tsx: const ADVERTISED_ONLY_ACTIONS:
      /**
     
      ## src/hooks/changeTrackingHandler.test.ts ##
    -@@ src/hooks/changeTrackingHandler.test.ts: describe("handleChangeTrackingCommand (runner/snake_case)", () => {
    -       ];
    -       ct.peekBuffer = vi.fn().mockReturnValue(fixture);
    - 
    --      const result = (await handleChangeTrackingCommand(
    --        ct,
    --        "get_changes_since",
    --        {},
    --        deps,
    --      )) as { events: unknown[]; count: number };
    -+      const result = (await handleChangeTrackingCommand(ct, "get_changes_since", {}, deps)) as {
    -+        events: unknown[];
    -+        count: number;
    -+      };
    - 
    -       expect(result.count).toBe(2);
    -     });
    -@@ src/hooks/changeTrackingHandler.test.ts: describe("handleChangeTrackingCommand (runner/snake_case)", () => {
    -         {
    -           recordedAt: 200,
    -           diff: {
    --            changes: {},
    -+            changes: { modified: [], appeared: [], disappeared: [] },
    -             contentChanges: {
    -               textChanges: [{ elementId: target }],
    -               metricChanges: [],
    -@@ src/hooks/changeTrackingHandler.test.ts: describe("handleChangeTrackingCommand (runner/snake_case)", () => {
    -         {
    -           recordedAt: 300,
    -           diff: {
    --            changes: { modified: [{ elementId: "other-id" }] },
    -+            changes: { modified: [{ elementId: "other-id" }], appeared: [], disappeared: [] },
    -           },
    -         },
    -         // Route-change — must be excluded by type discriminator
     @@ src/hooks/changeTrackingHandler.test.ts: describe("handleChangeTrackingCommand (runner/snake_case)", () => {
            expect(result.map((e) => e.recordedAt)).toEqual([100, 200]);
          });
    @@ src/hooks/changeTrackingHandler.test.ts: describe("handleChangeTrackingCommand (
     +        expect(entry.diff.changes.modified).toHaveLength(50);
     +      });
     +
    -+      it("get_element_history finds an element past the cut", async () => {
    ++      it("get_element_history finds and keeps an element past the cut", async () => {
     +        ct.peekBuffer = vi.fn().mockReturnValue([entry]);
     +
     +        const result = (await handleChangeTrackingCommand(
    @@ src/hooks/changeTrackingHandler.test.ts: describe("handleChangeTrackingCommand (
     +        )) as Array<{ diff: { changes: { modified: unknown[] } } }>;
     +
     +        expect(result).toHaveLength(1);
    -+        expect(result[0].diff.changes.modified).toHaveLength(20);
    ++        // The 20 shown, plus the requested element's own row.
    ++        expect(result[0].diff.changes.modified).toHaveLength(21);
    ++        expect(result[0].diff.changes.modified.at(-1)).toEqual(modified[49]);
     +      });
     +    });
     +
    @@ src/hooks/changeTrackingHandler.test.ts: describe("handleChangeTrackingCommand (
            ct.peekBuffer = vi.fn().mockReturnValue([]);
            await expect(
     
    - ## src/hooks/changeTrackingHandler.ts ##
    -@@
    -  * Dispatches snake_case change tracking commands to a ChangeTracker instance.
    -  */
    - 
    -+import { capDiff } from "@qontinui/ui-bridge/ai";
    -+
    - // ---------------------------------------------------------------------------
    - // Minimal interface describing the ChangeTracker methods used by dispatch.
    - // ---------------------------------------------------------------------------
    -@@ src/hooks/changeTrackingHandler.ts: export interface ChangeTrackerLike {
    -   peekBuffer?(): unknown[];
    - }
    - 
    -+/** How many changes of each sort one answered diff lists (the SDK's own default). */
    -+const MAX_LISTED_CHANGES = 20;
    -+
    -+/**
    -+ * A `peekBuffer()` entry as this handler answers it. The SDK buffers diffs
    -+ * uncapped and with an empty `summary`, so that a reader can match against
    -+ * every change; `capDiff` cuts the lists, keeps the totals and writes the
    -+ * summary. A route-change entry has no diff and is answered as it is.
    -+ */
    -+function answeredEntry<T>(entry: T): T {
    -+  const diff = (entry as { diff?: Parameters<typeof capDiff>[0] }).diff;
    -+  return diff ? { ...entry, diff: capDiff(diff, MAX_LISTED_CHANGES) } : entry;
    -+}
    -+
    - /** Dependencies needed only for the `structured_changes` command. */
    - export interface ChangeTrackingDeps {
    -   /* eslint-disable @typescript-eslint/no-explicit-any */
    -@@ src/hooks/changeTrackingHandler.ts: export async function handleChangeTrackingCommand(
    -       const since = Number(params.since ?? 0);
    -       const limit = Number(params.limit ?? 100);
    -       const buffer = (ct.peekBuffer?.() ?? []) as Array<{ recordedAt: number }>;
    --      const events = buffer.filter((e) => e.recordedAt > since).slice(-limit);
    -+      const events = buffer
    -+        .filter((e) => e.recordedAt > since)
    -+        .slice(-limit)
    -+        .map(answeredEntry);
    -       return { events, count: events.length };
    -     }
    -     case "get_element_history": {
    -@@ src/hooks/changeTrackingHandler.ts: export async function handleChangeTrackingCommand(
    -       };
    - 
    -       const buffer = (ct.peekBuffer?.() ?? []) as CandidateEntry[];
    --      return buffer.filter(
    --        (e) => e.type !== "route-change" && mentionsId(e.diff),
    --      );
    -+      // Matched on the uncapped lists, then cut.
    -+      return buffer
    -+        .filter((e) => e.type !== "route-change" && mentionsId(e.diff))
    -+        .map(answeredEntry);
    -     }
    -     default:
    -       return undefined;
    -
      ## src/hooks/ui-bridge-events/textActionRequests.dom.test.ts ##
    -@@ src/hooks/ui-bridge-events/textActionRequests.dom.test.ts: describe("find_by_text §4.6", () => {
    - });
    - 
    - describe("click_by_text §4.6", () => {
    --  it("clicks a plain element and echoes its text", () => {
    -+  it("clicks a plain element and echoes its text", async () => {
    -     mount(`<button id="a">Go now</button>`);
    -     const onClick = vi.fn();
    -     document.getElementById("a")!.addEventListener("click", onClick);
    --    const r = runClickByTextRequest({ text: "go now", tag: "button" });
    -+    const r = await runClickByTextRequest({ text: "go now", tag: "button" });
    -     expect(onClick).toHaveBeenCalledTimes(1);
    -     expect(r.success && r.data.element.text).toBe("Go now");
    -   });
    - 
    --  it("never echoes text from inside a boundary", () => {
    -+  it("never echoes text from inside a boundary", async () => {
    -     mount(`<section data-bridge-redact="true"><button>Reveal token-7</button></section>`);
    --    const r = runClickByTextRequest({ text: "reveal", tag: "button" });
    -+    const r = await runClickByTextRequest({ text: "reveal", tag: "button" });
    -     expect(JSON.stringify(r)).not.toContain("token-7");
    -   });
    - 
    --  it("a miss is an ELEMENT_NOT_FOUND error", () => {
    --    expect(runClickByTextRequest({ text: "nothing here" })).toMatchObject({
    -+  it("a miss is an ELEMENT_NOT_FOUND error", async () => {
    -+    expect(await runClickByTextRequest({ text: "nothing here" })).toMatchObject({
    -       success: false,
    -       code: "ELEMENT_NOT_FOUND",
    -     });
    -@@ src/hooks/ui-bridge-events/textActionRequests.dom.test.ts: describe("click_by_text §4.6", () => {
    - });
    - 
    - describe("click_by_selector §4.6", () => {
    --  it("scrubs the echo of a clicked element inside a boundary", () => {
    -+  it("scrubs the echo of a clicked element inside a boundary", async () => {
    -     mount(`<section data-bridge-redact="true"><button id="s">pw-hunter2</button></section>`);
    --    const r = runClickBySelectorRequest({ selector: "#s", index: null });
    -+    const r = await runClickBySelectorRequest({ selector: "#s", index: null });
    -     expect(r.success).toBe(true);
    -     expect(JSON.stringify(r)).not.toContain("hunter2");
    -     expect(r.success && r.data.element.text).toBe(REDACTED_VALUE);
    -   });
    - 
    --  it("requires a selector", () => {
    --    expect(runClickBySelectorRequest({})).toMatchObject({ success: false, code: "INVALID_PARAMS" });
    -+  it("requires a selector", async () => {
    -+    expect(await runClickBySelectorRequest({})).toMatchObject({
    -+      success: false,
    -+      code: "INVALID_PARAMS",
    -+    });
    -   });
    - 
    --  it("refuses an index that is not a non-negative integer, clicking nothing", () => {
    -+  it("refuses an index that is not a non-negative integer, clicking nothing", async () => {
    -     mount(`<button class="b">one</button><button class="b">two</button>`);
    -     const onClick = vi.fn();
    -     for (const b of Array.from(document.querySelectorAll(".b"))) {
    -       b.addEventListener("click", onClick);
    -     }
    -     for (const bad of [-1, 1.5, "1", true]) {
    --      const r = runClickBySelectorRequest({ selector: ".b", index: bad });
    -+      const r = await runClickBySelectorRequest({ selector: ".b", index: bad });
    -       expect(r).toMatchObject({ success: false, code: "INVALID_PARAMS" });
    -       if (!r.success) expect(r.error).toContain("index");
    -     }
    -     expect(onClick).not.toHaveBeenCalled();
    -   });
    - 
    --  it("clicks the indexed match for a valid index", () => {
    -+  it("clicks the indexed match for a valid index", async () => {
    -     mount(`<button class="b">one</button><button class="b">two</button>`);
    --    const r = runClickBySelectorRequest({ selector: ".b", index: 1 });
    -+    const r = await runClickBySelectorRequest({ selector: ".b", index: 1 });
    -     expect(r.success && r.data.element.text).toBe("two");
    -   });
    - });
    - 
    - describe("click_by_text index", () => {
    --  it("refuses index, as the HTTP door does, and clicks nothing", () => {
    -+  it("refuses index, as the HTTP door does, and clicks nothing", async () => {
    -     mount(`<button id="a">Go now</button>`);
    -     const onClick = vi.fn();
    -     document.getElementById("a")!.addEventListener("click", onClick);
    --    const r = runClickByTextRequest({ text: "go now", tag: "button", index: 0 });
    -+    const r = await runClickByTextRequest({ text: "go now", tag: "button", index: 0 });
    -     expect(r).toMatchObject({ success: false, code: "INVALID_PARAMS" });
    -     expect(onClick).not.toHaveBeenCalled();
    +@@ src/hooks/ui-bridge-events/textActionRequests.dom.test.ts: describe("click_by_text index", () => {
        });
      });
      
    @@ src/hooks/ui-bridge-events/textActionRequests.dom.test.ts: describe("click_by_te
      describe("click position", () => {
        function box(el: HTMLElement): void {
          el.getBoundingClientRect = () =>
    --      ({ left: 100, top: 50, width: 40, height: 20, right: 140, bottom: 70, x: 100, y: 50 }) as DOMRect;
    -+      ({
    -+        left: 100,
    -+        top: 50,
    -+        width: 40,
    -+        height: 20,
    -+        right: 140,
    -+        bottom: 70,
    -+        x: 100,
    -+        y: 50,
    -+      }) as DOMRect;
    -   }
    - 
    --  it("click_by_text scrolls, then sends the pointer sequence at position", () => {
    -+  it("click_by_text scrolls, then sends the pointer sequence at position", async () => {
    -     mount(`<button id="a">Go now</button>`);
    -     const el = document.getElementById("a")!;
    -     box(el);
    -@@ src/hooks/ui-bridge-events/textActionRequests.dom.test.ts: describe("click position", () => {
    -         if (t === "click") at = [(e as MouseEvent).clientX, (e as MouseEvent).clientY];
    -       });
    -     }
    --    const r = runClickByTextRequest({ text: "go now", tag: "button", position: { x: 3, y: 7 } });
    -+    const r = await runClickByTextRequest({
    -+      text: "go now",
    -+      tag: "button",
    -+      position: { x: 3, y: 7 },
    -+    });
    -     expect(r.success).toBe(true);
    -     expect(el.scrollIntoView).toHaveBeenCalledWith({ block: "center" });
    -     expect(seen).toEqual(["scroll", "pointerdown", "mousedown", "pointerup", "mouseup", "click"]);
    -     expect(at).toEqual([103, 57]);
    -   });
    - 
    --  it("click_by_selector without position aims at the centre", () => {
    -+  it("click_by_selector without position aims at the centre", async () => {
    -     mount(`<button id="s">x</button>`);
    -     const el = document.getElementById("s")!;
    -     box(el);
    -@@ src/hooks/ui-bridge-events/textActionRequests.dom.test.ts: describe("click position", () => {
    -     el.addEventListener("click", (e) => {
    -       at = [(e as MouseEvent).clientX, (e as MouseEvent).clientY];
    -     });
    --    expect(runClickBySelectorRequest({ selector: "#s", position: null }).success).toBe(true);
    -+    expect((await runClickBySelectorRequest({ selector: "#s", position: null })).success).toBe(
    -+      true,
    -+    );
    -     expect(at).toEqual([120, 60]);
    -   });
    - 
    --  it("refuses a malformed position on both doors, clicking nothing", () => {
    -+  it("refuses a malformed position on both doors, clicking nothing", async () => {
    -     mount(`<button id="a">Go now</button>`);
    -     const onClick = vi.fn();
    -     document.getElementById("a")!.addEventListener("click", onClick);
    --    for (const bad of [{ x: 1 }, { x: "1", y: 2 }, { x: NaN, y: 0 }, { x: 0, y: Infinity }, [1, 2], 5, "c"]) {
    --      const a = runClickByTextRequest({ text: "go now", position: bad });
    --      const b = runClickBySelectorRequest({ selector: "#a", position: bad });
    -+    for (const bad of [
    -+      { x: 1 },
    -+      { x: "1", y: 2 },
    -+      { x: NaN, y: 0 },
    -+      { x: 0, y: Infinity },
    -+      [1, 2],
    -+      5,
    -+      "c",
    -+    ]) {
    -+      const a = await runClickByTextRequest({ text: "go now", position: bad });
    -+      const b = await runClickBySelectorRequest({ selector: "#a", position: bad });
    -       for (const r of [a, b]) {
    -         expect(r).toMatchObject({ success: false, code: "INVALID_PARAMS" });
    -         if (!r.success) expect(r.error).toContain("position");
     
      ## src/hooks/ui-bridge-events/textActionRequests.ts ##
     @@ src/hooks/ui-bridge-events/textActionRequests.ts: import {
    -   findByTextPrimitive,
    -   clickByTextPrimitive,
    -   clickBySelectorPrimitive,
    --  primaryClickSyncAt,
    -+  gatedPrimaryClick,
    +   gatedPrimaryClick,
      } from "@qontinui/ui-bridge/control";
      import { REDACTED_VALUE, isContentRedacted } from "@qontinui/ui-bridge";
     -import type { FindByTextHit, ClickEcho } from "@qontinui/ui-bridge/control";
    @@ src/hooks/ui-bridge-events/textActionRequests.ts: export type ClickPosition = {
      
      /**
       * The clicker both click requests hand the primitives: scroll the target into
    -- * view, then send the SDK's shared primary-click sequence (pointer + mouse
    -- * events, focus, `click`) at `position`. `primaryClickSyncAt` does not scroll,
    -- * so the scroll stays here, before the click reads the target's box. A native
    -- * `el.click()` fired no pointer events and carried no point, so a canvas or
    -- * pointer-driven handler never saw the click.
    +- * view, then the SDK's `gatedPrimaryClick` at `position`, the adapter its own
    +- * relay and standalone server pass. It refuses a hidden, disabled or covered
    +- * target, dispatching nothing; otherwise it sends the shared primary-click
    +- * sequence (pointer + mouse events, focus, `click`). It does not scroll, so the
    +- * scroll stays here, before the gates and the click read the target's box.
     + * view, then the SDK's `gatedPrimaryClick` at `position`. It refuses a target
     + * that is not rendered, disabled or covered by another element, having
     + * dispatched nothing, and otherwise sends the shared primary-click sequence
     + * (pointer + mouse events, focus, `click`). It does not scroll, so the scroll
     + * stays here, before the click reads the target's box.
       */
    --function scrollAndClickAt(position: ClickPosition | undefined): (el: HTMLElement) => void {
    +-function scrollAndClickAt(position: ClickPosition | undefined) {
    +-  return (el: HTMLElement) => {
     +function scrollAndClickAt(position: ClickPosition | undefined): GatedClicker {
    -   return (el) => {
    ++  return (el) => {
          el.scrollIntoView({ block: "center" });
    --    primaryClickSyncAt(el, position);
    -+    return gatedPrimaryClick(el, position);
    -   };
    - }
    - 
    -@@ src/hooks/ui-bridge-events/textActionRequests.ts: function scrollAndClickAt(position: ClickPosition | undefined): (el: HTMLElement
    -  */
    - function parsePosition(
    -   position: unknown,
    --): { ok: true; value: ClickPosition | undefined } | { ok: false; outcome: TextActionOutcome<never> } {
    -+):
    -+  | { ok: true; value: ClickPosition | undefined }
    -+  | { ok: false; outcome: TextActionOutcome<never> } {
    -   if (position === undefined || position === null) return { ok: true, value: undefined };
    -   if (typeof position === "object" && !Array.isArray(position)) {
    -     const { x, y } = position as { x?: unknown; y?: unknown };
    --    if (typeof x === "number" && Number.isFinite(x) && typeof y === "number" && Number.isFinite(y)) {
    -+    if (
    -+      typeof x === "number" &&
    -+      Number.isFinite(x) &&
    -+      typeof y === "number" &&
    -+      Number.isFinite(y)
    -+    ) {
    -       return { ok: true, value: { x, y } };
    -     }
    -   }
    -@@ src/hooks/ui-bridge-events/textActionRequests.ts: function invalidIndex(index: unknown): TextActionOutcome<never> | null {
    +     return gatedPrimaryClick(el, position);
        };
    - }
    - 
    --export function runClickByTextRequest(params: {
    -+export async function runClickByTextRequest(params: {
    -   text?: string;
    -   tag?: string;
    +@@ src/hooks/ui-bridge-events/textActionRequests.ts: export async function runClickByTextRequest(params: {
        exact?: boolean;
        index?: unknown;
        position?: unknown;
    --}): TextActionOutcome<{ clicked: true; element: ClickEcho }> {
    +-}): Promise<TextActionOutcome<{ clicked: true; element: ClickEcho }>> {
     +}): Promise<TextActionOutcome<ClickByResult>> {
        // The HTTP door refuses `index` here; the relay door must not quietly
        // click a different element than the caller asked for.
    @@ src/hooks/ui-bridge-events/textActionRequests.ts: function invalidIndex(index: u
            code: "INVALID_PARAMS",
          };
        }
    -   const position = parsePosition(params.position);
    -   if (!position.ok) return position.outcome;
    -   return outcome(
    --    clickByTextPrimitive(
    -+    await clickByTextPrimitive(
    -       params.text,
    -       { tag: tagName(params.tag), exact: params.exact ?? undefined },
    -       scrollAndClickAt(position.value),
    -@@ src/hooks/ui-bridge-events/textActionRequests.ts: export function runClickByTextRequest(params: {
    -   );
    - }
    - 
    --export function runClickBySelectorRequest(params: {
    -+export async function runClickBySelectorRequest(params: {
    +@@ src/hooks/ui-bridge-events/textActionRequests.ts: export async function runClickBySelectorRequest(params: {
        selector?: string;
        index?: unknown;
        position?: unknown;
    --}): TextActionOutcome<{ clicked: true; element: ClickEcho }> {
    +-}): Promise<TextActionOutcome<{ clicked: true; element: ClickEcho }>> {
     +}): Promise<TextActionOutcome<ClickByResult>> {
        const bad = invalidIndex(params.index);
        if (bad) return bad;
        const position = parsePosition(params.position);
    -   if (!position.ok) return position.outcome;
    -   return outcome(
    --    clickBySelectorPrimitive(
    -+    await clickBySelectorPrimitive(
    -       params.selector,
    -       (params.index as number | null | undefined) ?? undefined,
    -       scrollAndClickAt(position.value),
    -
    - ## src/hooks/ui-bridge-events/usePageEvents.ts ##
    -@@ src/hooks/ui-bridge-events/usePageEvents.ts: export function usePageEvents(context: Pick<UIBridgeEventContext, "bridgeRef" |
    - 
    -         case "click_by_text": {
    -           try {
    --            const outcome = runClickByTextRequest(
    -+            const outcome = await runClickByTextRequest(
    -               (payload.params || {}) as {
    -                 text?: string;
    -                 tag?: string;
    -@@ src/hooks/ui-bridge-events/usePageEvents.ts: export function usePageEvents(context: Pick<UIBridgeEventContext, "bridgeRef" |
    - 
    -         case "click_by_selector": {
    -           try {
[cut: the whole range-diff is 683 lines; the command above prints it]
```

