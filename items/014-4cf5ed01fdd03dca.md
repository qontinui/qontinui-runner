# Item 14: `4cf5ed01fdd03dca` (outside)

The closer changed this where nothing conflicted. `lane` is what a plain rebase gives, `resolved` what the closer made of it.

- File: `src/components/terminal/sharedPoll.test.tsx`, line 297 of the result
- Plan of the lane side: `2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread`
- Released commit `c617e7f539d520962cb7e91f3f96bce68e809ff7`, now `3da73d6df1ea34b3621e19b299ab3788ff2b691a`
- The other side was written by:
  (not found)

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
    const { prCi } = useSessionFacts({ rows: NO_ROWS, org: { phase: "loading" }, ...infos });
```

## Resolved (what the closer made of it)

```
    const infos = useSessionInfoList(ids);
    const { digests } = useSessionDigests(ids);
    const transcripts = useTranscriptSessions();
>>> from here
    const { prCi } = useSessionFacts({
      rows: NO_ROWS,
      org: { phase: "loading" },
      closing: { kind: "reading" },
      ...infos,
    });
<<< to here
    return { infos, digests, transcripts, prCi };
  }
  const NO_ROWS: never[] = [];
```

## Hints for this file

- test guard, shape 1: line:usePolls:const { prCi } = useSessionFacts({ rows: NO_ROWS, org: { phase: "loading" }, ...infos }); line added by #1 missing from test usePolls: const { prCi } = useSessionFacts({ rows: NO_ROWS, org: { phase: "loading" }, ...infos });
- test guard, shape 2: added:usePolls:...infos, line no source wrote, and not an assertion, in usePolls: ...infos,
- test guard, shape 2: added:usePolls:closing: { kind: "reading" }, line no source wrote, and not an assertion, in usePolls: closing: { kind: "reading" },
- test guard, shape 2: added:usePolls:const { prCi } = useSessionFacts({ line no source wrote, and not an assertion, in usePolls: const { prCi } = useSessionFacts({
- test guard, shape 2: added:usePolls:org: { phase: "loading" }, line no source wrote, and not an assertion, in usePolls: org: { phase: "loading" },
- test guard, shape 2: added:usePolls:rows: NO_ROWS, line no source wrote, and not an assertion, in usePolls: rows: NO_ROWS,
