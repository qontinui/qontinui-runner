# Item 20: `aa7ffbac7786de8a` (conflict)

Both sides changed this place.

- File: `src/hooks/changeTrackingHandler.ts`, line 277 of the result
- Plan of the lane side: `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed`
- Released commit `e7f6f4a9ac09d9064390d709201e83b9b2727b35`, now `5dac62770bf196ca2d9507e0cc26719acc1ceb12`
- The other side was written by:
- `d67dfdf29fc2` fix(ui-bridge): bump @qontinui/ui-bridge to ^0.91.0 and adapt the relay to it, landed

## Message of the lane commit

```
fix: artifact saves persist, and a refused UI Bridge request is not a success

project.artifacts: bind and read `passed` as the integer the column is, store
the artifact's own createdAt, compare the passed/failed filters with 1/0 in the
query and the count, and keep one row whose source is not JSON from failing a
specId search.

Journey ledger: a workflow answer is an error edge only when its outcome is
`failed`. A run the app does not know, over WebSocket or HTTP, records none.

@qontinui/ui-bridge ^0.94.0: click-by-text and click-by-selector await the
SDK's gated click, answered change diffs are cut and summarized, and the
advertised verbs include setFiles. A click refused because its target is
hidden, disabled or covered keeps that reason. The /sdk routes that fall back
to the runner's own webview, and the control element-state route, pass a
refusal through instead of wrapping it in a success.

The local stand-in for @qontinui/ui-bridge/artifacts is gone; the published
types serve.

Plan: 2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed phases: 4
Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
Change-Id: Ic9c15fac0ee394e282ad806d55a52172f91945ca
Session-Id: e49ffe09-899f-4467-a329-67cfc0264546
Session-Name: resume-unit-dcdc9e34-phase-4-e950f398
Rebased-By: 133581b6-3dee-49b1-a0ab-90d4a10aa4d3


```

## Before (what both sides started from)

```
      return buffer.filter(
        (e) => e.type !== "route-change" && mentionsId(e.diff),
      );
```

## Landed (the default branch)

```
      // Matched on the uncapped lists, so an id past the cap is still found.
      return buffer
        .filter((e) => e.type !== "route-change" && mentionsId(e.diff))
        .map((e) => cappedEntryFor(e, id));
```

## Lane (the released commit)

```
      // Matched on the uncapped lists, then cut.
      return buffer
        .filter((e) => e.type !== "route-change" && mentionsId(e.diff))
        .map(answeredEntry);
```

## Resolved (what the closer made of it)

```
      };

      const buffer = (ct.peekBuffer?.() ?? []) as CandidateEntry[];
>>> from here
      // Matched on the uncapped lists, so an id past the cap is still found.
      return buffer
        .filter((e) => e.type !== "route-change" && mentionsId(e.diff))
        .map((e) => cappedEntryFor(e, id));
<<< to here
    }
    default:
      return undefined;
```

## Hints for this file

- original: `.map(answeredEntry);` (needed 2 times, there 0)
- original: `// Matched on the uncapped lists, then cut.` (needed 1 times, there 0)
- original: `const diff = (entry as { diff?: Parameters<typeof capDiff>[0] }).diff;` (needed 1 times, there 0)
- original: `return diff ? { ...entry, diff: capDiff(diff, MAX_LISTED_CHANGES) } : entry;` (needed 1 times, there 0)
- original: `* A `peekBuffer()` entry as this handler answers it. The SDK buffers diffs` (needed 1 times, there 0)
- original: `* every change; `capDiff` cuts the lists, keeps the totals and writes the` (needed 1 times, there 0)
- original: `* summary. A route-change entry has no diff and is answered as it is.` (needed 1 times, there 0)
- original: `* uncapped and with an empty `summary`, so that a reader can match against` (needed 1 times, there 0)
- original: `/** How many changes of each sort one answered diff lists (the SDK's own default). */` (needed 1 times, there 0)
- original: `const MAX_LISTED_CHANGES = 20;` (needed 1 times, there 0)
- original: `function answeredEntry<T>(entry: T): T {` (needed 1 times, there 0)
- original: `import { capDiff } from "@qontinui/ui-bridge/ai";` (needed 1 times, there 0)
- main: `}` (needed 13 times, there 12)
