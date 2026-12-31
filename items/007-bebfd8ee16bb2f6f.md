# Item 7: `bebfd8ee16bb2f6f` (generated)

Both sides changed this place.

- File: `pnpm-lock.yaml`, line 6778 of the result
- Plan of the lane side: `2026-11-07-an-sdk-contract-never-counts-a-skipped-check-as-passed`
- Released commit `e7f6f4a9ac09d9064390d709201e83b9b2727b35`, now `a415b76dfc71778c64750761567a4c388cfdab24`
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
      '@qontinui/ui-bridge': 0.88.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2)
```

## Landed (the default branch)

```
      '@qontinui/ui-bridge': 0.91.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2)
```

## Lane (the released commit)

```
      '@qontinui/ui-bridge': 0.94.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2)
```

## Resolved (what the closer made of it)

```

  '@qontinui/navigation@0.4.0(@qontinui/ui-bridge@0.94.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2))(react@19.2.5)':
    optionalDependencies:
>>> from here
      '@qontinui/ui-bridge': 0.94.0(react-dom@19.2.5(react@19.2.5))(react@19.2.5)(ws@8.23.2)
<<< to here
      react: 19.2.5

  '@qontinui/shared-types@0.6.0': {}
```

## Hints for this file

None.
