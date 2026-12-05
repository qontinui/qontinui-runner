---
name: pr-status
description: Show fresh PR status cards from coord's twin — never from memory. Calls the coord_pr_status MCP read (mine=true for your own authored PRs, or a specific repo+number) and renders each card with an explicit freshness indicator. Use this instead of grepping memory + `gh pr view` when you need to know what a PR is doing right now; PR state is high-churn twin state, so a memory snapshot is stale the moment it's written.
user-invocable: true
---

# pr-status

Answer "what is PR #N doing right now?" from coord's **freshness-gated twin**,
not from a memory file. PR status is continuous, high-churn state; a memory line
is a snapshot written at one instant and is stale the moment it lands (see the
`#676` incident: memory said "CONFLICTING against main" when the PR had **merged
4.5h earlier**). coord already models per-PR state with an honest freshness
stamp — this skill is the session-facing read of it.

## What it does

Calls the **`coord_pr_status`** MCP read and renders the returned card(s). The
tool is read-only, fleet-wide, and needs **no device-scoped JWT** — it works on
the standard session identity (it mirrors `coord_query_ci_state`'s auth-agnostic
handler).

Three shapes:

- **`/pr-status`** (no args) → `coord_pr_status(mine=true)` — the PRs authored by
  *this* session (resolved via the PR↔session worktree mapping). Renders one card
  per authored PR.
- **`/pr-status <owner/repo> <number>`** → `coord_pr_status(repo, number)` — one
  specific PR's card, including **post-land** PRs (a merged PR still answers, with
  `merged_at` + `merge_commit`; if the row aged out after branch deletion the card
  is reconstructed from `pr_events` and flagged `reconstructed_from_events`).
- **`/pr-status <owner/repo> <head-branch>`** → `coord_pr_status(repo, head_branch)`
  — the coord equivalent of `gh pr list --head <branch>`. Answers
  `{cards, unservable, note}`: one card per PR coord holds on that branch (open
  first, then newest), `unservable` for a PR it lists but cannot build a card
  for, and `cards: []` plus a `note` when it holds none. That empty answer is a
  statement about coord's twin, not GitHub: a PR opened moments ago may not be
  ingested yet.

## Instructions

1. **Resolve the call shape** from the args:
   - No args → call the MCP tool `coord_pr_status` with `{ "mine": true }`.
   - `<owner/repo> <number>` → call `coord_pr_status` with
     `{ "repo": "<owner/repo>", "number": <n> }`.
   - `<owner/repo> <anything that is not a positive integer>` → call
     `coord_pr_status` with `{ "repo": "<owner/repo>", "head_branch": "<it>" }`
     and render each entry of `cards` as below; list `unservable` and `note`
     verbatim after them.
2. **Call the tool.** `coord_pr_status` is in the read-only tool allow-set, so a
   normal session can call it directly. If it comes back
   unknown/method-not-found (per-agent allow-set masking), or the session's
   coord-mcp server failed to connect, fall back to the HTTP
   route via `pr-status.sh`, which sits next to this SKILL.md — run it as
   `bash <path-to-this-skill-dir>/pr-status.sh --mine` (or
   `--repo <owner/repo> --number <n>`, or
   `--repo <owner/repo> --head-branch <branch>`), never through a `qontinui-claude-config`
   checkout, which a provisioned copy of this skill does not have. A provisioned
   copy on a device with no config checkout cannot open a stdio entry yet, and
   reports `STDIO_SHIM_PARSER_ABSENT`: the skill's render does not carry the shim.
   It mirrors the `/gate` transport
   cascade: first a sweep of the runner-written `.mcp.json` doors (loopback
   only; a proxy-shaped entry, or a stdio `coord-mcp-shim.py` entry opened through
   the shim's `--print-door`), then the acting-bearer token. **Never** claim a status you
   did not read from the twin. If it fails, the error names WHY (a local fault
   is reported as one, never as "coord unreachable"); if the transport is fine
   and coord declined the call, it says so and stops rather than retrying.
   The acting-bearer half reports the same typed causes `/coord-revive` does —
   `HELPER_NOT_FOUND` / `NO_TOKEN` / `MINT_FAILED` / `PRESENTER_NOT_ADMITTED` / `HELPER_DEPS_MISSING` — so
   "the helper is missing" and "coord refused the mint" are never both reported
   as `$COORD_AGENT_JWT` being unset. A sweep that found **no** door says so
   too, rather than letting the bearer note stand for the whole cascade.
3. **Render each card** as a compact, honest line. Lead with the freshness so the
   reader can never mistake a stale read for a fresh one:

   ```
   qontinui-runner#676  MERGED  ✔ fresh (verified 13:54Z)
     merge_commit 7b5814ec · merged_at 2026-07-06T13:54Z
   ```
   ```
   qontinui-coord#988  OPEN  ⚠ STALE (last verified 41m ago — refresh before acting)
     merge_state: dirty · mergeable: false · checks: 4/5 · blockers: textual conflict
     deps: stacked-on qontinui-schemas#42
   ```

   Freshness glyphs from the card's `confidence` field:
   - `fresh` → `✔ fresh`
   - `stale` → `⚠ STALE (refresh before acting)`
   - `unknown` → `? UNKNOWN (never hydrated — refresh before acting)`

   Always print `last_verified_at`. Print `blockers`, `required_checks` rollup,
   and `dep_edges` when non-empty. For a reconstructed card, print
   `(reconstructed from pr_events — repo_branches row aged out)`.

   Always print `labels` (the card's `coord.pr_labels` rows, `{name, source,
   added_at}`), as `labels: <name> (<source>), …`, or `labels: (none)` for
   `[]`. A card with NO `labels` key comes from a coord build predating the
   field: print `labels: ? UNKNOWN (older coord)`. This is the
   only card field showing the `coord_skill` rows coord never mirrors to
   GitHub, so it can differ from `gh pr view --json labels`. **`labels: null`
   is UNKNOWN** (coord could not read the table), not "no labels": print
   `labels: ? UNKNOWN (read failed)` and never render it as an empty list.
   `[]` means coord looked and found none. For a PR with **no card at all**
   the HTTP twin is `GET /coord/agent-pr-labels?repo=<owner/name>&pr_number=<n>`
   (device or agent JWT; `coord-read.ps1 labels` in the `coord` Agent Skill).

   Always print supersession, read from `superseded_by_status` first. A
   declaration is intent, not proof that this PR's code landed, so a line never
   says more than its fields. On `recorded`, print one line per `superseded_by`
   entry, and always print one line per `superseded_by_refused` entry. Each is a
   single line, whatever its length:

   ```
   declared successor: <successor> (<successor_state>, read <successor_read>, successor land <successor_land_stamp> <successor_land.merge_commit>, content <content.tree>, <content.identical>/<content.paths> paths identical, differing <content.differing as JSON>) — verify content before closing
   refused successor: <successor> (<arm>, <author_association>, refused <refused_at>, <successor_state>, read <successor_read>, successor land <successor_land_stamp> <successor_land.merge_commit>) — verify content by hand
   ```

   `successor land` is the successor's land, not proof this PR's code is
   on the base, and `content noop` alone is not equivalence: print the counts
   beside it.

   The commit is what a reader compares this PR against to verify content. Coord
   fills `successor_land` only when the stamp is `terminal`, so any other stamp
   prints `?` there, and a `?` leaves nothing to compare against. A `?` for
   `content` is UNKNOWN, not "not equivalent". Print `differing` as the JSON array
   coord serves, because a path can hold a comma or a parenthesis. It is capped at
   20 paths and can be `[]` while the counts disagree, so only the counts say
   whether every path is identical.

   The other values of `superseded_by_status`, each printed as a single line:

   - `none_recorded`: `superseded by: none recorded (UNKNOWN, not "not
     superseded")`.
   - `read_failed`: `superseded by: ? UNKNOWN (read failed)`.
   - No such key (a coord build predating it): `superseded by: ? UNKNOWN (older
     coord)`.
   - `null` or any other value: `superseded by: ? UNKNOWN (unrecognised status
     <value>)`.

   `superseded_by_refused: []` prints nothing. `null` prints
   `refused successor: ? UNKNOWN (read failed)`, and a card with no such key
   prints `refused successor: ? UNKNOWN (older coord)`.

   A `supersedes #N` declaration has three outcomes, and each has its own
   field. `superseded_by` lists successors whose declaration coord RECORDED.
   `superseded_by_refused` lists those it REFUSED, and names the reason in
   `arm`. `superseded_by_pending` lists those it COULD NOT DECIDE: the
   author-permission lookup erred, so the declaration waits for the backfill
   to re-read it. `lookup_error` gives the cause (`budget_cooldown`,
   `budget_paced`, `github_status_<code>` or `other`), and `backfill.state`
   says how far that re-read has got. A `none_recorded` status beside a
   non-empty pending list therefore means pending, not "not superseded". Print
   one line per pending entry:

   ```
   pending successor: <successor> (lookup <lookup_error>, pending since <pending_since>, backfill <backfill>, <successor_state>, read <successor_read>, successor land <successor_land_stamp>) — coord has not decided; <remedy>
   ```

   `<backfill>` is rendered from `backfill.state` as follows:
   - `failed` or `deferred` prints as-is, followed by
     `(<backfill.outcome>, at <backfill.at>)`.
   - `not_attempted_or_unrecorded` prints as `? UNKNOWN (no backfill trace)`.
   - `outside_backfill_window` prints as-is. The backfill will not re-read
     that declaration again.

   `<remedy>` depends on whether the successor has landed:
   - When `successor_land_stamp` is `terminal` (so `successor_land` is set),
     print `coord_declare_supersession records it if the successor is yours`.
     That door re-checks the successor's author and its land on the server.
   - When it is `current_head`, `superseded_head` or `terminal_uncorroborated`,
     print the same text. Note that the door
     decides land by its own `pr_merged` verdict, so it may still refuse. A
     refusal naming its land check means "not landed yet".
   - Otherwise, and when `backfill.state` is not `outside_backfill_window`,
     print `it records on the next backfill re-read or webhook;
     coord_declare_supersession applies only once the successor lands`.
   - Otherwise, when it is `outside_backfill_window`, print `the backfill
     will not re-read it; a new webhook records it, or
     coord_declare_supersession once the successor lands`.

   `superseded_by_pending: []` prints nothing. `null` prints
   `pending successor: ? UNKNOWN (read failed)`, and a card with no such key
   prints `pending successor: ? UNKNOWN (older coord)`.

   The successor's own card answers the same question from the other side.
   `declares_supersession` holds one entry per predecessor that its title
   declares or the agent door recorded. Each entry has a `state` of
   `recorded`, `refused`, `pending` or `not_recorded`. Print each entry as
   `declares supersession of <predecessor>: <state>`, with `not_recorded`
   printed as `not_recorded (UNKNOWN, not "nothing declared")`. `[]` means
   neither the title nor an agent declaration names a predecessor. `null`,
   or no such key, prints `declares supersession: ? UNKNOWN`.

   On every supersession line (declared, refused, pending, declares
   supersession), the same two rules apply:
   - A `null` or missing field, or an empty string, prints `?`, never a guess.
   - A value of `backfill.state`, `lookup_error` or a `declares_supersession`
     `state` outside the sets above prints
     `? UNKNOWN (unrecognised <field> <value>)`.
4. **Never cache the result in memory.** The whole point is that this read is
   always fresh and self-describing. If you want to record something durable
   about the PR, record the **narrative** (why it exists, its recurring failure
   pattern, what supersedes it) keyed by PR *number* — never its live status.
   See memory `feedback_pr_status_is_twin_state`.

## Why not `gh pr view` + memory?

- `gh pr view` is fresh but un-cached and un-contextualized — you re-derive it
  every time (the `#676` session ran it ~8 times and still held a wrong model).
- A memory line is contextualized but silently stale.
- `coord_pr_status` is both fresh **and** self-describing about its freshness
  (`confidence` + `last_verified_at`), and it retains post-land state — the one
  thing a bare `gh` call and a memory file each individually cannot give you.
