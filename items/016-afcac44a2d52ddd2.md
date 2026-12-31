# Item 16: `afcac44a2d52ddd2` (outside)

The closer changed this where nothing conflicted. `lane` is what a plain rebase gives, `resolved` what the closer made of it.

- File: `src/components/terminal/useSessionManager.status.test.tsx`, line 214 of the result
- Plan of the lane side: `2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread`
- Released commit `c617e7f539d520962cb7e91f3f96bce68e809ff7`, now `3da73d6df1ea34b3621e19b299ab3788ff2b691a`
- The other side was written by:
- `7260fa39bb54` feat: a finished session closes its own tab (plan 2026-12-23-finished-sessions-close-themselves), landed

## Message of the lane commit

```
perf(terminal): the Session Manager's polls run once per window

Every Terminal page polled session infos, transcript digests, PR CI states and
the transcript list for nearly the same sessions, and all pages did so in the
same moment: with 23 pages, 23 reads of each kind every 30 s. The pages now
share one read for the ids of all of them. One read runs at a time, and each
page is updated in a task of its own, so that typed text gets in between.

What the accounts have used is read once per window, too, and the poll for file
locks is gone, because nothing showed its result.

Plan: 2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread phases: 3
Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
Session-Id: df556722-ed8c-4a60-88c8-e2a4089c6402
Session-Name: sessions-more-performant
Rebased-By: df556722-ed8c-4a60-88c8-e2a4089c6402

```

## Before, Landed

Not shown for a change outside a conflict: the text below is what both sides together give.

## Lane (what a plain rebase gives)

```
```
(nothing here: this side has no such line at this place, because it deleted it, moved it or never had it)

## Resolved (what the closer made of it)

```
    desktopNotify: false,
    onRefreshSessions: () => {},
    onResumeSession: async () => "resumed" as const,
>>> from here
    onResumeTarget: async () => "resumed" as const,
<<< to here
    onSelectSession: () => {},
    onFocusSessionTab: () => {},
    onGoToPane: () => "not-found" as const,
```

## Hints for this file

- main: `onGoToPane: () => "not-found",` (needed 1 times, there 0)
- main: `onResumeTarget: async () => "resumed",` (needed 1 times, there 0)
- main: `onCloseSessionTab?: (tabId: string) => unknown;` (needed 1 times, there 0)
- original: `onCloseSessionTab?: (tabId: string) => void;` (needed 1 times, there 0)
- successor: `onGoToPane: () => "not-found" as const,` (glue: a line neither side wrote)
- successor: `onResumeTarget: async () => "resumed" as const,` (glue: a line neither side wrote)
- successor: `onCloseSessionTab?: (tabId: string) => unknown;` (glue: a line neither side wrote)
- test guard, shape 2: line:Page:onGoToPane: () => "not-found", base line missing or changed in test Page: onGoToPane: () => "not-found",
- test guard, shape 2: line:Page:onResumeTarget: async () => "resumed", base line missing or changed in test Page: onResumeTarget: async () => "resumed",
- test guard, shape 2: added:pageOf:onGoToPane: () => "not-found" as const, line no source wrote, and not an assertion, in pageOf: onGoToPane: () => "not-found" as const,
- test guard, shape 2: added:pageOf:onResumeTarget: async () => "resumed" as const, line no source wrote, and not an assertion, in pageOf: onResumeTarget: async () => "resumed" as const,
