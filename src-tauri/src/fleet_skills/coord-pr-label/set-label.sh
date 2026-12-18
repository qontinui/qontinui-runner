#!/usr/bin/env bash
# coord-pr-label — set a coord:* label on a PR via gh + record in coord.pr_labels.
#
# Phase 2 D2.6 of the PR Merge Orchestrator (Qontinui's design plan
# 2026-05-21-pr-merge-orchestrator-design, held in the maintainers' corpus).
#
# Validates the label against the `coord:*` namespace, adds the label over
# the REST issues-labels route (`gh api -X POST repos/<o>/<r>/issues/<n>/labels`
# -- NOT `gh pr edit --add-label`, whose GraphQL prefetch still selects the
# retired `repository.pullRequest.projectCards` field and exits 1 before
# touching the label on gh 2.46.0, measured 2026-09-03), then POSTs the same label to
# coord's `POST /pr-merge/labels` so the row in `coord.pr_labels`
# carries `source='coord_skill'` + tenant resolved from the caller's
# agent_id (= the agent_worktrees row's tenant_id) -- written only once that
# tenant is PROVEN to own the repo -- and finally READS the row back through
# coord's `GET /coord/agent-pr-labels` rather than trusting the write's 200.
#
# Exit codes: 0 ok (written AND read back) | 2 usage / invalid label |
# 3 gh failed, or the label is not on the PR (not a stale strip) | 4 coord refused, failed, or CONTRADICTED its own write |
# 5 coord row withheld (write tenant not proven to own the repo) |
# 6 written but read-back UNKNOWN (the read door could not be asked) |
# 7 the edge is already satisfied: NOT-SENT (pre-flight: upstream already landed)
#   or STRIPPED-STALE (added, then a recorded removal, upstream landed) |
# 8 the GitHub label read-back could not be made (UNKNOWN, never ok; at the
#   final re-read coord may already carry its row).
# No success line is printed on gh's exit code alone: the PR's labels are READ
# back from GitHub after the add and again before the final ok.

set -euo pipefail

REPO=""
PR=""
LABEL=""
DRY_RUN=0

usage() {
  cat <<'EOF'
Usage: set-label.sh --repo <owner/name> --pr <n> --label "coord:<key>[=<value>]"
                    [--dry-run]

Options:
  --dry-run          Validate the label (namespace grammar + GitHub's 50-char
                     label-name ceiling) and exit. Nothing is sent to GitHub or
                     coord, and QONTINUI_AGENT_ID is not required. It therefore
                     cannot check whether the label EXISTS -- that needs a send
                     -- and the report says so rather than leaving "is valid" to
                     imply it.

Required env:
  QONTINUI_AGENT_ID  — the spawning agent's UUID. Set by the agent-spawn
                       flow; if absent the skill exits with an error.

Optional env:
  COORD_URL          — coord base URL (then COORD_HTTP_URL). Default
                       https://coord.qontinui.io. A ws:// or wss:// value is
                       coord's websocket door and is ignored.

Exit codes:
  0  ok -- GitHub label read back present (after the add AND before this line),
     coord row written AND read back present
  2  usage error or invalid label (nothing sent)
  3  the GitHub-side label add failed, or GitHub accepted it and the label is
     NOT on the PR (removed by someone, or no removal visible) for a reason
     other than a stale-dep strip. After the coord write, coord may hold a row:
     the message says so when it read one back.
  4  coord refused or failed the write, or its read door CONTRADICTED it
     (answered 200 without the label coord said it wrote)
  5  coord row WITHHELD -- the write tenant was not proven to own the repo
  6  written but read-back UNKNOWN -- the read door (GET /coord/agent-pr-labels)
     could not be asked: unreachable, 401, 404 (a coord predating the door
     404s for everyone), 5xx, an unparseable body, or no credential. Never ok.
  7  the dependency edge is already satisfied -- its upstream PR has landed --
     so this run sets no label and nothing needs doing (NOT-SENT reads no labels). Two verdicts:
     NOT-SENT (the pre-flight read the upstream as landed; nothing was sent)
     and STRIPPED-STALE (GitHub recorded a removal of this add). After the
     coord write, a STRIPPED-STALE line says whether coord still holds a row.
  8  GitHub accepted the add but the PR's labels could not be READ back, so
     whether the label is on the PR is UNKNOWN. Never ok. Raised right after
     the add (nothing sent to coord) or at the final re-read (coord may already
     carry its row).

Examples:
  set-label.sh --repo qontinui/qontinui-coord --pr 75 \
      --label "coord:upstream-of=qontinui/qontinui-schemas#42"
  set-label.sh --repo qontinui/qontinui-coord --pr 75 --label coord:merge-strategy=squash

No label holds a PR. To hold one, place a coord hold (a runner proxy may filter
coord_set_pr_hold from your session's list; then use coord's own POST /mcp door
or the HTTP twin POST /coord/repos/<owner>/<repo>/pull-requests/<n>/hold):
  coord_set_pr_hold {"repo":"qontinui/qontinui-coord","pr_number":75,"held":true,"reason":"<why>"}
To release it on a condition, give the hold a gate_id.
On a repo whose own auto-merge.yml lands PRs, ignores a coord hold and honours
an auto-merge:hold label (check its header), a coord hold holds nothing: label
the PR auto-merge:hold instead. To release that,
remove the label and re-fire the PR's lint (push, or gh run rerun <the head's
lint run id>): removing it alone does not land the PR.
EOF
}

# ----- arg parse --------------------------------------------------------------

# `shift 2` on a valueless flag fails under `set -e` and exits 1 with NO
# message at all, so check arity explicitly and say which flag is bare.
need_value() {
  if [[ $# -lt 2 ]]; then
    echo "error: $1 needs a value" >&2
    usage >&2
    exit 2
  fi
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --repo)  need_value "$@"; REPO="$2";  shift 2 ;;
    --pr)    need_value "$@"; PR="$2";    shift 2 ;;
    --label) need_value "$@"; LABEL="$2"; shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "error: unknown arg: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if [[ -z "$REPO" || -z "$PR" || -z "$LABEL" ]]; then
  echo "error: --repo, --pr, --label are all required" >&2
  usage >&2
  exit 2
fi

# Coord is the hosted service; a localhost default silently posted every
# label ingest at a port nothing listens on and reported it as "coord
# unreachable" (measured 2026-09-02). Precedence here: COORD_URL, then
# COORD_HTTP_URL, then the hosted base (other callers differ -- some read
# COORD_HTTP_URL only).
# A ws:// or wss:// COORD_URL is coord's WEBSOCKET door, not an HTTP base: the
# runner exports COORD_URL=wss://coord.qontinui.io/ws beside COORD_HTTP_URL into
# every session it spawns, so honouring it posted every label ingest at the
# websocket path and reported "coord unreachable" (measured 2026-09-26). Skip it
# and fall through to COORD_HTTP_URL, then the hosted base.
_coord_url_lc="${COORD_URL:-}"; _coord_url_lc="${_coord_url_lc,,}"  # scheme match is case-insensitive
case "$_coord_url_lc" in ws://*|wss://*) COORD_URL="" ;; esac
COORD_URL="${COORD_URL:-${COORD_HTTP_URL:-https://coord.qontinui.io}}"

# ----- validate against the coord:* namespace --------------------------------
# Mirrors qontinui-coord/crates/coord/src/pr_merge/labels_routes.rs::validate_label.
# Keeping the two in sync is a Phase 2 D2.6 requirement; coord's
# validate_label is the spec, and this mirror follows it.
#
# Last reconciled against coord `origin/main` @ 5980f086d (2026-11-02): every
# arm matches, including the priority / clears-red / destructive-attested
# provenance refusals. Two deliberate divergences: `blocked` / `experimental`,
# refused here and accepted as inert by coord; and the three gate-override
# flags (credibility-override, blast-radius-override, migrate-repair), refused
# here ahead of qontinui-coord#4002, which makes coord honour them only from
# GitHub and refuse them at its door. Cite the REF, not a local checkout, when you re-sync: the arms
# below are ordered as coord orders them, because order is load-bearing (a
# bespoke arm must precede the generic `parameterised labels need "=value"`
# fallthrough, or it never fires).

# Mirrors `labels_routes.rs::repo_segments_well_formed` -- a `<owner>/<repo>`
# value must have BOTH segments non-empty. Without this the skill green-lit
# `coord:upstream-of=/repo#1` and `coord:upstream-of=qontinui/#1`, which coord
# then refused at the write surface: a pre-flight that says "valid" for a label
# the server rejects is worse than no pre-flight.
repo_segments_well_formed() {
  local repo="$1"
  case "$repo" in
    */*) [[ -n "${repo%%/*}" && -n "${repo#*/}" ]]; return $? ;;
    *)   return 0 ;;
  esac
}

# Mirrors Rust `n.parse::<i32>()` in the dep-label / stacked-on arms.
# `^[0-9]+$` was NOT equivalent and diverged BOTH ways: it accepted
# `#2147483648` and `#99999999999999999999` (which coord rejects as i32
# overflow -- the same green-light-then-server-refuses failure that
# `repo_segments_well_formed` exists to prevent), and it rejected `#-1`,
# `#+1` and `#-2147483648` (which coord accepts).
#
# Whether a NEGATIVE pr_number ought to be legal is a separate question,
# and the answer is not this file's to give: change `labels_routes.rs`
# first and re-mirror. A mirror that "improves on" its source is drift.
#
# Leading zeros are the trap: bare `(( 007 ))` octal-parses, and `(( 008 ))`
# is a hard error. Three mechanisms interact below, and their relationship
# is NOT symmetric -- an earlier draft of this comment called the first two
# "redundant with each other", which is false in one direction:
#
#   * `10#` is DEFENCE-IN-DEPTH, fully covered by the strip loop. After
#     stripping there is never a leading zero left to octal-parse, so
#     removing `10#` alone drifts from `parse::<i32>()` on ZERO inputs.
#
#   * The strip loop is LOAD-BEARING TWICE. Beyond octal, it normalises
#     length BEFORE the `<= 10` guard runs -- and that ordering is the
#     whole point. Without it, `+00000000000` (11 zero chars) is rejected
#     by the length guard while Rust parses it as 0. Removing the strip
#     loop alone drifts on every zero-padded value over 10 characters.
#
#   * The `<= 10` length guard stops a REAL wrap, not a hypothetical one.
#     Values just above a multiple of 2^64 wrap into range: 2^64+5 =
#     18446744073709551621 evaluates to 5 in bash's 64-bit arithmetic, so
#     without the guard it would be ACCEPTED while coord rejects it --
#     the green-light-then-server-refuses class again.
#
# All three are pinned by the corpus (`#008`/`#09` for octal,
# `#00000000008` at 11 chars for the strip-before-guard ordering, and
# `#18446744073709551621` for the wrap). Do not delete one on the strength
# of a green suite without re-running the differential.
parses_as_i32() {
  local n="$1" digits sign=""
  [[ "$n" =~ ^[+-]?[0-9]+$ ]] || return 1
  digits="$n"
  case "$n" in
    -*) sign="-"; digits="${n#-}" ;;
    +*) digits="${n#+}" ;;
  esac
  while [[ "${digits:0:1}" == "0" && ${#digits} -gt 1 ]]; do
    digits="${digits:1}"
  done
  (( ${#digits} <= 10 )) || return 1
  if [[ "$sign" == "-" ]]; then
    (( 10#$digits <= 2147483648 ))
  else
    (( 10#$digits <= 2147483647 ))
  fi
}

validate_label() {
  local label="$1"
  if [[ "${label:0:6}" != "coord:" ]]; then
    echo "error: label must start with \"coord:\"" >&2
    return 1
  fi
  local rest="${label:6}"

  # Reject coord-set labels
  case "$rest" in
    state=*|blocked-by=*|specialist-decision=*)
      echo "error: coord-set label \"$label\" cannot be authored via skill" >&2
      return 1
      ;;
  esac

  # Retired hold-labels — rejected with guidance (mirrors coord's
  # RETIRED_HOLD_LABEL_ERR; retired 2026-06-20, nothing consumes the rows).
  case "$rest" in
    operator-review|version-bump|version-bump=*)
      echo "error: $label: retired label — labels no longer hold PRs; place a coord hold (coord_set_pr_hold {repo, pr_number, held: true, reason}); to release it on a condition, give the hold a gate_id. On a repo whose auto-merge.yml honours an auto-merge:hold label instead of a coord hold, label the PR auto-merge:hold (to release: remove the label, then re-fire the PR's lint)" >&2
      return 1
      ;;
  esac

  # `blocked` / `experimental` are the same retirement. coord matches them in
  # `data/repo_branches.rs` `inert_hold_labels` and posts
  # `render_inert_hold_label_comment` telling the author they do NOT hold the
  # PR; their only live effects are downgrading dequeue routing (Contending, no
  # fast-land) and dropping the PR out of topological-merge readiness. An
  # author reaching for them wants a hold, so refuse and name the one that
  # works. (Accepting them here was the 2026-07-10 incident's
  # shape: a PR "held" by `coord:blocked` auto-merged once green.)
  case "$rest" in
    blocked|experimental)
      echo "error: $label: retired hold label — it does not hold the PR, which still auto-merges once green. To hold a PR, place a coord hold (coord_set_pr_hold {repo, pr_number, held: true, reason}); to release it on a condition, give the hold a gate_id. On a repo whose auto-merge.yml honours an auto-merge:hold label instead of a coord hold, label the PR auto-merge:hold (to release: remove the label, then re-fire the PR's lint)" >&2
      return 1
      ;;
  esac

  # The merge-train priority lane. Rejected here with the working
  # alternative named — mirrors coord's `PRIORITY_LABEL_ERR`. This arm ALSO
  # catches the parameterised form (`coord:priority=1`), which must never be
  # accepted: the lever is ONE BIT, and an author writing `=1` is reaching for
  # numeric levels that do not exist. Before this arm existed the bare flag
  # fell through to the generic `parameterised labels need "=value"` while
  # `priority=1` reported `unknown coord:* label key` — two different
  # unhelpful errors for one cause, and neither naming the fix.
  case "$rest" in
    priority|priority=*)
      echo "error: coord:priority must be set on the PR itself (\`gh api -X POST repos/<owner>/<repo>/issues/<n>/labels -f 'labels[]=coord:priority'\`), and any holder of repo write — agent or operator — may set it on its own authority. A skill-set row is invisible on GitHub and inert in the merge scheduler, which only honours source='github' (provenance, not authority). Read it back with \`gh api repos/<owner>/<repo>/issues/<n>/labels\`. The label moves the queue only while COORD_MERGE_PRIORITY=on is deployed: read priority_reason on the queued row (coord_query_train_health -> candidates_in_flight) — 'label' = honoured; label_expired / label_ignored_multi_repo / label_not_github / aged / red_main_fix / attested_destructive_migration = this label did not count; 'none' = lane off or label not yet mirrored; a PR listed under queued_conflicting_head_details instead is parked on a conflicting head, and no label moves it until that conflict is resolved" >&2
      return 1
      ;;
  esac

  # The DECLARED cross-repo red-main-fix edge -- the same provenance gate as
  # `coord:priority`, mirrored from coord's refusal: coord honours
  # `coord:clears-red=[<owner>/]<repo>` ONLY from a GitHub-applied label
  # (source='github', set by a holder of repo write), and its own label door
  # refuses the key. A skill-set row would be inert, so refuse here too and
  # name the route that works (plan
  # 2026-09-28-ccfg-bundle-parity-bound-outruns-runner-train-latency Phase 5).
  # The bare flag is caught too, so every spelling gets the one useful error.
  case "$rest" in
    clears-red|clears-red=*)
      echo "error: coord:clears-red must be set on the PR itself (\`gh api -X POST repos/<owner>/<repo>/issues/<n>/labels -f 'labels[]=coord:clears-red=<repo>'\`) — a skill-set row is invisible on GitHub and inert in the merge scheduler, which only honours source='github'" >&2
      return 1
      ;;
  esac

  # The destructive-migration attestation -- the same provenance gate, mirrored
  # from coord's DESTRUCTIVE_ATTESTED_LABEL_ERR. Every value is refused, well
  # formed or not. Without this arm the bare label reports `parameterised labels
  # need "=value"` and adding a digest then reports `unknown coord:* label key`.
  case "$rest" in
    destructive-attested|destructive-attested=*)
      echo "error: coord:destructive-attested=<digest12> must be set on the PR itself by a holder of repo write (\`gh api -X POST repos/<owner>/<repo>/issues/<n>/labels -f 'labels[]=coord:destructive-attested=<digest12>'\`), then read back with \`gh api repos/<owner>/<repo>/issues/<n>/labels\`. coord honours only source='github' rows of this label and its door refuses a skill-set row." >&2
      return 1
      ;;
  esac

  # The three GATE-OVERRIDE labels — the same provenance gate as
  # `coord:priority`, ahead of coord's own refusal (qontinui-coord#4002, coord's
  # `GATE_OVERRIDE_LABELS`; plan
  # 2026-11-08-coord-builds-a-fork-prs-tree-with-repository-secrets Phase 2).
  # Each RELEASES a block, so once #4002 lands coord honours each ONLY from a
  # GitHub-applied label (source='github', set by a holder of repo write), and
  # its label door refuses all three. Until then coord still accepts a
  # skill-set row; a GitHub-applied label works before and after, so this
  # mirror refuses now:
  #
  # - `credibility-override` releases the Tier-7 credibility gate;
  # - `blast-radius-override` releases the Tier-8b blast-radius block;
  # - `migrate-repair` releases the merge scheduler's migrate hold.
  #
  # After #4002 a skill-set row is inert, so refuse here and name the route that
  # works. (A skill-set row written before coord refuses these is promoted to
  # source='github' when GitHub carries the label, so a GitHub application is
  # never shadowed by one.) Every spelling, parameterised or not, gets the one
  # error.
  case "$rest" in
    credibility-override|credibility-override=*|blast-radius-override|blast-radius-override=*|migrate-repair|migrate-repair=*)
      local gl="coord:${rest%%=*}"
      echo "error: ${gl} must be set on the PR itself by a holder of repo write: \`gh pr edit <n> --add-label ${gl}\`, or when that fails \`gh api -X POST repos/<owner>/<repo>/issues/<n>/labels -f 'labels[]=${gl}'\`, then read it back with \`gh api repos/<owner>/<repo>/issues/<n>/labels\`. A skill-set row is refused because coord honours this label only from source='github' rows once qontinui-coord#4002 lands; a GitHub-applied label works before and after." >&2
      return 1
      ;;
  esac

  # Parameterised labels — must have key=value
  if [[ "$rest" != *=* ]]; then
    echo "error: parameterised labels need \"=value\"" >&2
    return 1
  fi
  local key="${rest%%=*}"
  local value="${rest#*=}"
  if [[ -z "$value" ]]; then
    echo "error: value after \"=\" cannot be empty" >&2
    return 1
  fi

  case "$key" in
    upstream-of|downstream-of)
      if [[ "$value" != *#* ]]; then
        echo "error: $key: missing \"#<pr_number>\"" >&2
        return 1
      fi
      local repo_part="${value%%#*}"
      local n_part="${value#*#}"
      if [[ -z "$repo_part" ]]; then
        echo "error: $key: missing repo" >&2
        return 1
      fi
      if ! repo_segments_well_formed "$repo_part"; then
        echo "error: $key: empty owner or repo segment around \"/\"" >&2
        return 1
      fi
      if ! parses_as_i32 "$n_part"; then
        echo "error: $key: pr_number must be int" >&2
        return 1
      fi
      ;;
    stacked-on)
      # `#<n>` (same repo, back-compat) OR `[<owner>/]<repo>#<n>` —
      # an empty repo part is the same-repo form.
      if [[ "$value" != *#* ]]; then
        echo "error: stacked-on: missing \"#<pr_number>\"" >&2
        return 1
      fi
      local repo_part="${value%%#*}"
      # An EMPTY repo part is the legitimate same-repo form (`=#<n>`); only a
      # non-empty one has segments to check.
      if [[ -n "$repo_part" ]] && ! repo_segments_well_formed "$repo_part"; then
        echo "error: stacked-on: empty owner or repo segment around \"/\"" >&2
        return 1
      fi
      local n_part="${value#*#}"
      if ! parses_as_i32 "$n_part"; then
        echo "error: stacked-on: pr_number must be int" >&2
        return 1
      fi
      ;;
    requires-tag)
      : # any non-empty value
      ;;
    merge-strategy)
      case "$value" in
        squash|rebase|merge) : ;;
        *) echo "error: merge-strategy: must be one of squash|rebase|merge" >&2; return 1 ;;
      esac
      ;;
    *)
      echo "error: unknown coord:* label key \"$key\"" >&2
      return 1
      ;;
  esac
  return 0
}

if ! validate_label "$LABEL"; then
  exit 2
fi

# ----- GitHub's label-name ceiling (deliberately NOT part of the mirror) -----
# GitHub caps a label NAME at 50 characters. coord has no such rule and should
# not grow one: `coord.pr_labels` stores a text column and the cap belongs to
# the GitHub API, not to the namespace. So this check lives OUTSIDE
# validate_label above, which mirrors labels_routes.rs::validate_label -- do
# not fold it in, or the next sync against coord will delete it as "not in
# coord".
#
# Without this pre-flight the caller gets GitHub's own mis-signposted pair:
#   gh label create        -> HTTP 422 ... name is too long (maximum is 50 characters)
#   gh pr edit --add-label -> '<label>' not found
# and the second one reads as a MISSING-label problem, sending the caller off
# to create a label that cannot exist.
#
# With the 8-character owner `qontinui` and a 4-digit PR number, the FULL
# `owner/repo#n` form overflows once the repo name reaches 17 characters
# (`downstream-of`), 19 (`upstream-of`) or 20 (`stacked-on`). The owner-dropped
# SHORT form always fits: it is 25 + name characters, and the longest repo name
# in the org is 23. Stated as a rule because a list of overflowing repo names
# goes stale on every rename -- #297's list already missed two. See SKILL.md,
# "GitHub caps a label name at 50 characters".

GH_LABEL_MAX=50

# Owner-dropped short form of a dep label: `<owner>/<repo>#<n>` -> `<repo>#<n>`,
# which coord canonicalizes back via `coord.tenant_repos` -- the grammar's own
# owner-optional arm, not a workaround.
#
# Prints NOTHING unless the short form is (a) a label this script would itself
# accept and (b) still the same repo. A suggestion the validator rejects, or one
# that silently retargets the edge at a different owner's repo, is worse than no
# suggestion at all -- the caller is being told to trust it. So the owner must
# match the owner of --repo (coord canonicalizes a bare name to the TENANT's
# owner, which is a round trip only for our own owner), and the candidate is run
# through the real validate_label rather than eyeballed.
#
# The owner proxy is deliberately CONSERVATIVE: it can only ever withhold a
# suggestion, never emit a retargeting one. It also withholds in three benign
# cases -- a --repo with no owner, an owner differing only in case (GitHub is
# case-insensitive here, this comparison is not), and a tenant owning repos
# under a second org. That is degradation, not a wrong answer; do not "fix" it
# by loosening the match.
#
# The validate_label round-trip is a BACKSTOP, not a reachable branch: given the
# guards above, `short` is valid by construction. It is kept so that editing
# those guards cannot silently start emitting a label the validator rejects.
# The self-test therefore does not assert it independently, and cannot.
#
# $1 = the label, $2 = the owner to expect (from --repo).
short_form() {
  local label="$1" expect_owner="$2"
  local rest="${label#coord:}"
  case "$rest" in
    upstream-of=*|downstream-of=*|stacked-on=*) : ;;
    *) return 0 ;;
  esac
  local key="${rest%%=*}"
  local value="${rest#*=}"
  [[ "$value" == *#* ]] || return 0
  local repo_part="${value%%#*}"
  local n_part="${value#*#}"
  [[ -n "$expect_owner" && "$repo_part" == "$expect_owner"/* ]] || return 0
  local bare="${repo_part#*/}"
  # a plain repo name: non-empty, and not itself a path
  [[ -n "$bare" && "$bare" != */* ]] || return 0
  local short="coord:$key=$bare#$n_part"
  validate_label "$short" >/dev/null 2>&1 || return 0
  printf '%s' "$short"
}

if (( ${#LABEL} > GH_LABEL_MAX )); then
  echo "error: label is ${#LABEL} characters; GitHub caps a label name at $GH_LABEL_MAX" >&2
  echo "       \"$LABEL\"" >&2
  SHORT="$(short_form "$LABEL" "${REPO%%/*}")"
  if [[ -n "$SHORT" && ${#SHORT} -le $GH_LABEL_MAX ]]; then
    echo "       drop the owner -- coord restores it via coord.tenant_repos:" >&2
    echo "         --label \"$SHORT\"   (${#SHORT} chars)" >&2
  else
    echo "       shorten the value; see SKILL.md, \"GitHub caps a label name at 50 characters\"" >&2
  fi
  echo "       NOTE: gh reports this as \"'<label>' not found\", which is NOT a" >&2
  echo "       missing-label problem -- gh label create cannot succeed either." >&2
  exit 2
fi

# ----- what a dry run CANNOT check -------------------------------------------
# `'<label>' not found` has TWO causes (SKILL.md, "Failure modes"). The ceiling
# check above closes cause 2 -- over 50 characters, therefore uncreatable -- and
# the diagnosis after the label-add call (`gh api … issues/<n>/labels`) below closes cause 1. A dry run reaches
# NEITHER end of that pair: it sends nothing, so it cannot ask GitHub whether the
# label exists, and an unqualified "is valid" is exactly the reassurance that
# invites the caller to assume it did. The real run then contradicts it, which
# leaves a `--dry-run` user in the same place #318 found them -- one entry point
# over.
#
# It says NOT CHECKED and never "does not exist": a dry run has no evidence in
# either direction, and reporting a label somebody already created as absent
# would be a fresh mis-signpost rather than a fix.
#
# The `gh label create` line is printed only for an OPEN-VALUED KEY, and the arm
# is KEYED rather than inferred from the presence of `=`. That distinction is the
# whole correctness of the split:
#
#   * OPEN-valued -- `upstream-of` / `downstream-of` / `stacked-on` carry a PR
#     number and are unique to the pair they wire; `requires-tag` carries a
#     caller-chosen pattern. Nothing pre-creates those, so `not found` is the
#     expected first answer for a new one and the create command is the fix.
#   * CLOSED -- `merge-strategy`, whose value
#     is one of exactly three strings (`squash|rebase|merge`). Those are
#     repo-wide labels somebody creates once, so pointing at a repo-wide mutation
#     for one signposts work nobody needs -- the same over-broad-advice failure
#     the post-gh arm below narrows its match to avoid.
#
# A `*=*` test looks equivalent and is not: it sweeps `merge-strategy` in with
# the dep labels and then justifies the advice with "unique to the PR pair",
# which is a claim about a key that label is not. Same `case` shape as
# `short_form` above, for the same reason -- the set of keys is the fact, not the
# punctuation.
dry_run_existence_note() {
  echo "note: NOT checked -- whether \"$LABEL\" exists as a label in $REPO."
  echo "      A dry run sends nothing, so it cannot ask. This is the one cause of"
  echo "      \"'<label>' not found\" the ceiling check above does not cover."
  case "${LABEL#coord:}" in
    upstream-of=*|downstream-of=*|stacked-on=*|requires-tag=*)
      echo "      This key is open-valued, so its labels are not created on demand --"
      echo "      a dep label's value is unique to the PR pair it wires. If nobody has"
      echo "      created this one, a real send fails until you run:"
      echo "        gh label create \"$LABEL\" --repo $REPO"
      ;;
  esac
}

if [[ "$DRY_RUN" == "1" ]]; then
  echo "ok: label \"$LABEL\" is valid (${#LABEL}/$GH_LABEL_MAX chars) -- dry run, nothing sent"
  dry_run_existence_note
  exit 0
fi

if [[ -z "${QONTINUI_AGENT_ID:-}" ]]; then
  echo "error: QONTINUI_AGENT_ID env var unset — coord-side ingest needs it" >&2
  exit 2
fi

# ----- GitHub read-back: no success claim rests on gh's exit code ------------
#
# A 2xx from `POST issues/<n>/labels` says GitHub ACCEPTED the add, not that the
# label is on the PR when the caller reads this output. Measured 2026-11-17 on
# qontinui/qontinui-coord#4227: `coord:downstream-of=qontinui/qontinui-web#2281`
# was added at 09:50:21 and removed by qontinui-merge-orchestrator at 09:50:23,
# because web#2281 had already LANDED (09:25:43) and coord strips a waiting-side
# dep label whose upstream has landed. The script printed `ok: gh added label`,
# then coord's write answered written=1 and its read door listed nothing -- a
# "CONTRADICTION" that was in fact coord doing its job, and the report said
# "gh-side label add succeeded (canonical)" about a label that was not there.
#
# So: (a) before sending a dep label, its upstream PR (this PR, for upstream-of) is read, and
# one that has already landed is answered as NOT-SENT (exit 7) with
# nothing sent; (b) after the add, the PR's labels are READ BACK from GitHub,
# and only `present` lets the script go on; (c) before the final `ok:`, and
# before calling a missing coord row a contradiction, GitHub is read again,
# because coord's strip can land after (b). A label that is gone is explained
# from the PR's own `unlabeled` events: removed + upstream landed is exit 7,
# anything else is an error naming who removed it (or that nobody did).
RC_STRIPPED_STALE=7
RC_GH_READBACK_UNKNOWN=8

# dep_upstream -> prints `<owner>/<repo>#<n>` of the PR whose LANDING satisfies
# this label's dependency edge, or nothing for a label that carries no edge OR
# whose upstream is not named unambiguously. downstream-of / stacked-on name it;
# upstream-of=X says X waits on THIS PR. A BARE `<repo>#<n>` prints nothing:
# coord resolves its owner under the owning tenant's org, not from --repo, so a
# guess here could read another org's PR and drop a live edge as "stale".
dep_upstream() {
  local rest="${LABEL#coord:}" key val
  key="${rest%%=*}"; val="${rest#*=}"
  case "$key" in
    downstream-of|stacked-on) ;;
    upstream-of) printf '%s#%s' "$REPO" "$PR"; return 0 ;;
    *) return 0 ;;
  esac
  case "$val" in
    \#*)    printf '%s%s' "$REPO" "$val" ;;
    */*\#*) printf '%s' "$val" ;;
  esac
}

# pr_landed <owner/repo#n> -> PL_STATE: landed | open | closed_unlanded | unknown,
# and PL_NOTE. coord's rebase-ff land leaves a PR CLOSED with merged_at null, so
# a closed PR carrying `coord:landed` is landed too; a closed one without it is not.
PL_PULL_JQ='[.state, (.merged_at // ""), ((.labels // []) | map(.name) | any(. == "coord:landed"))] | map(tostring) | join("|")'
pr_landed() {
  local ref="$1" out rc=0 st merged lbl
  PL_STATE=unknown; PL_NOTE="gh could not read $ref"
  out="$(gh api "repos/${ref%%#*}/pulls/${ref##*#}" \
    --jq "$PL_PULL_JQ" 2>/dev/null)" || rc=$?
  if (( rc != 0 )) || [[ -z "$out" ]]; then return 0; fi
  # A `|`, not a tab: tab is IFS WHITESPACE, so an empty merged_at between two tabs
  # would collapse and shift `false` into the merged_at field.
  IFS='|' read -r st merged lbl <<<"$out"
  lbl="${lbl%$'\r'}"
  if [[ -n "$merged" ]]; then PL_STATE=landed; PL_NOTE="merged at $merged"
  elif [[ "$st" == closed && "$lbl" == true ]]; then PL_STATE=landed; PL_NOTE="closed with coord:landed -- coord's rebase-ff land"
  elif [[ "$st" == closed ]]; then PL_STATE=closed_unlanded; PL_NOTE="closed without landing"
  elif [[ "$st" == open ]]; then PL_STATE=open; PL_NOTE="open"
  fi
}

# gh_label_state -> GL_STATE: present | absent | unknown (the read failed).
gh_label_state() {
  local out rc=0
  GL_STATE=unknown
  out="$(gh api "repos/$REPO/issues/$PR/labels" --paginate --jq '.[].name' 2>/dev/null)" || rc=$?
  if (( rc != 0 )); then return 0; fi
  # GitHub label names are case-insensitive: an add naming an existing label in
  # another case attaches THAT label, under its stored spelling.
  # Compared in bash, not with `grep -i`: `grep -iF` aborts (SIGABRT) on the Git
  # for Windows grep 3.0 this fleet runs.
  local want="${LABEL,,}" line
  GL_STATE=absent
  while IFS= read -r line; do
    line="${line%$'\r'}"
    if [[ "${line,,}" == "$want" ]]; then GL_STATE=present; break; fi
  done <<<"$out"
}

# THIS run's add is identified by EVENT ID, not by clock: issue-event ids only
# grow, so a `labeled` event for $LABEL with an id above the highest one seen
# BEFORE the POST (PRE_ADD_ID, read by gh_pre_add_mark) is this run's -- and
# only if exactly one such event exists (two mean a peer added it too). A
# clock window cannot tell this run's add from a peer's or a retry's minutes
# earlier, and GitHub records no `labeled` event at all for an add that
# changed nothing. When PRE_ADD_ID could not be read, nothing is ours: fail
# closed. Two windows stay open and cannot be closed from here: a peer whose
# add lands between the mark and this run's POST makes the POST a no-op, and
# its event is then taken for this run's (the REST POST does not say whether
# the label was new); and events can lag the MARK as well as the POST, so a
# peer's add+strip finished just before the mark but not yet visible in it
# can surface afterwards as "the one new add". GR_EVENTS_JQ is shared with set-label-selftest.sh, which runs it.
GR_EVENTS_JQ='.[] | select(.event=="unlabeled" or .event=="labeled") | [.id, .created_at, .event, (.actor.login // "?"), .label.name] | @tsv'
PRE_ADD_OK=0
PRE_ADD_ID=0
PRE_ADD_WHY=""
PRE_ADD_PRESENT=0

# gh_label_events -> GE_OUT: this label's events, ascending by id; returns 1
# when the events cannot be read.
gh_label_events() {
  local out rc=0
  GE_OUT=""
  out="$(gh api "repos/$REPO/issues/$PR/events" --paginate --jq "$GR_EVENTS_JQ" 2>/dev/null | LC_ALL=C sort -n -t$'\t' -k1,1)" || rc=$?
  if (( rc != 0 )); then return 1; fi
  GE_OUT="$out"
}

# gh_pre_add_mark -> PRE_ADD_OK / PRE_ADD_ID: the highest `labeled` event id
# for $LABEL before this run's POST.
gh_pre_add_mark() {
  local id at ev who name
  PRE_ADD_OK=0; PRE_ADD_ID=0; PRE_ADD_PRESENT=0
  # A label ALREADY on the PR makes this run's POST a no-op that records no
  # event, so any new `labeled` event would be someone else's: fail closed.
  # So does a labels read that cannot be made.
  gh_label_state
  case "$GL_STATE" in
    present) PRE_ADD_PRESENT=1; PRE_ADD_WHY="the label was already on the PR before this run's POST, so the POST recorded no add of its own"; return 0 ;;
    absent) ;;
    *) PRE_ADD_PRESENT=unknown; PRE_ADD_WHY="the PR's labels could not be read before the POST, so this run's add cannot be identified"; return 0 ;;
  esac
  if ! gh_label_events; then PRE_ADD_WHY="the PR's events could not be read before the POST, so this run's add cannot be identified"; return 0; fi
  while IFS=$'\t' read -r id at ev who name; do
    name="${name%$'\r'}"
    [[ "$id" =~ ^[0-9]+$ && "$ev" == labeled && "${name,,}" == "${LABEL,,}" ]] || continue
    if (( id > PRE_ADD_ID )); then PRE_ADD_ID="$id"; fi
  done <<<"$GE_OUT"
  PRE_ADD_OK=1
}

# gh_last_removal -> GR_BY / GR_AT of the `unlabeled` event that removed THIS
# run's add (see above), or both empty when there is none -- yet: events can
# lag the labels read -- or when this run's add cannot be told apart. Returns 1
# when the events are unreadable.
gh_last_removal() {
  local id at ev who name ours_id="" ours_n=0
  GR_BY=""; GR_AT=""
  gh_label_events || return 1
  [[ "$PRE_ADD_OK" == 1 ]] || return 0
  while IFS=$'\t' read -r id at ev who name; do
    name="${name%$'\r'}"
    [[ "$id" =~ ^[0-9]+$ && "${name,,}" == "${LABEL,,}" ]] || continue
    case "$ev" in
      labeled) if (( id > PRE_ADD_ID )); then ours_n=$((ours_n + 1)); ours_id="$id"; GR_BY=""; GR_AT=""; fi ;;
      unlabeled) if [[ -n "$ours_id" ]] && (( id > ours_id )); then GR_AT="$at"; GR_BY="$who"; fi ;;
    esac
  done <<<"$GE_OUT"
  if (( ours_n != 1 )); then GR_BY=""; GR_AT=""; fi
  return 0
}

stripped_stale_exit() { # <upstream> <what happened> <coord-row-note>
  echo "STRIPPED-STALE: \"$LABEL\" is not on $REPO#$PR -- its upstream $1 has already landed ($PL_NOTE)."
  echo "       $2"
  echo "       The dependency is already satisfied (coord strips such a label as stale; the removal"
  echo "       above names who removed this one) --"
  echo "       so nothing waits on it and nothing needs doing. This is not an ok (the label is not"
  echo "       set), and not a contradiction (a stale label is removed by design).$3"
  exit "$RC_STRIPPED_STALE"
}

# satisfied_not_sent_exit <upstream> -- the PRE-FLIGHT verdict. Nothing was
# added, so nothing was stripped and nothing about the PR's labels was read:
# it says only that the edge this label would declare is already satisfied.
satisfied_not_sent_exit() {
  echo "NOT-SENT: the edge \"$LABEL\" would declare on $REPO#$PR is already satisfied -- its"
  echo "       upstream $1 has already landed ($PL_NOTE). Nothing was sent to GitHub or coord,"
  echo "       so the edge gates nothing. Not an ok: this run set no label (the PR's labels were"
  echo "       not read)."
  exit "$RC_STRIPPED_STALE"
}

# label_gone_exit <when> <exit-if-not-a-stale-strip> [coord-row-note] -- the
# label is ABSENT on GitHub.
label_gone_exit() {
  local when="$1" fallback="$2" rownote="${3:-}" removal up
  PL_NOTE=""
  if gh_last_removal; then
    if [[ -n "$GR_BY" ]]; then removal="GitHub records it removed by $GR_BY at $GR_AT"
    elif [[ "$PRE_ADD_OK" != 1 ]]; then removal="no removal can be tied to THIS run's add -- $PRE_ADD_WHY -- so the cause is UNKNOWN"
    else removal="GitHub records no removal of THIS add (yet: events can lag; and an add is this run's only once exactly one new labeled event is visible), so the cause is UNKNOWN"; fi
  else
    removal="who removed it is UNKNOWN (the PR's events could not be read)"
  fi
  up="$(dep_upstream)"
  if [[ -n "$up" ]]; then
    pr_landed "$up"
    # Only a RECORDED removal of this add becomes STRIPPED-STALE; a landed
    # upstream with no visible removal is named below, but stays an error.
    if [[ "$PL_STATE" == landed && -n "$GR_BY" ]]; then
      stripped_stale_exit "$up" "GitHub accepted the add, then $removal ($when)." "$rownote"
    fi
  fi
  echo "error: \"$LABEL\" is NOT on $REPO#$PR $when, although GitHub accepted the add -- $removal." >&2
  if [[ -n "$up" ]]; then echo "       Its upstream $up reads: ${PL_NOTE:-not checked}." >&2; fi
  echo "       This is not an ok: read the PR's labels before relying on this edge.$rownote" >&2
  exit "$fallback"
}

# A dep label whose upstream (this PR, for upstream-of) has ALREADY landed declares
# a satisfied edge; a waiting-side one is stripped by coord
# within seconds of being added, so it is answered here and never sent. An
# unreadable upstream does not stop the add: the GitHub read-back below decides.
UPSTREAM="$(dep_upstream)"
case "${LABEL#coord:}" in
  downstream-of=*|stacked-on=*)
    if [[ -z "$UPSTREAM" ]]; then
      echo "note: the upstream's owner is not stated (coord resolves a bare <repo>#<n> under the owning tenant's org), so whether it has landed is not checked here -- the GitHub read-back decides."
    fi ;;
esac
if [[ -n "$UPSTREAM" ]] && command -v gh >/dev/null 2>&1; then
  pr_landed "$UPSTREAM"
  case "$PL_STATE" in
    landed) satisfied_not_sent_exit "$UPSTREAM" ;;
    unknown) echo "note: whether upstream $UPSTREAM has landed is UNKNOWN ($PL_NOTE); sending anyway -- the GitHub read-back decides." ;;
  esac
fi

# ----- step 1: gh-side label add ---------------------------------------------

if ! command -v gh >/dev/null 2>&1; then
  echo "error: gh CLI not on PATH — install + auth before running this skill" >&2
  exit 3
fi

# The REST issues/labels route, NOT `gh pr edit --add-label`. `gh pr edit`
# opens with a GraphQL query that still selects `projectCards`, and GitHub now
# answers that with `GraphQL: Projects (classic) is being deprecated ...
# (repository.pullRequest.projectCards)` -- non-zero exit, nothing applied,
# even for a label that exists (measured 2026-09-02, qontinui/qontinui-coord#1857,
# where the skill reported "gh pr edit failed" and the PR sat in coord's train
# with no dependency edge). The REST call carries no such query, and — unlike
# `gh pr edit` — does NOT create a missing dynamic-value label as a side
# effect; that is done explicitly below, on the 404 this route reports for one.
echo "step 1/3: gh api POST repos/$REPO/issues/$PR/labels \"$LABEL\""

# Mark the label's newest `labeled` event id BEFORE the POST, so a removal can
# be tied to THIS run's add (gh_last_removal).
gh_pre_add_mark

# gh's stderr is CAPTURED rather than let straight through, so that a
# `'<label>' not found` can be answered here instead of left for the caller to
# mis-read. It is re-emitted verbatim first: gh's own wording is the evidence
# for anything added below it, and swallowing it would trade one bad diagnostic
# for another.
#
# `2>&1 1>&3` is order-sensitive. Inside `$( )` stdout is the capture pipe, so
# stderr is pointed at that pipe FIRST and stdout is then restored to the real
# one through the saved fd -- which is why gh's success output (the PR URL)
# still reaches the terminal. Writing `1>&3 2>&1` captures stdout and leaks
# stderr, i.e. exactly backwards.
#
# The fd is allocated by bash (`{gh_out}`) rather than hardcoded as 3: a literal
# `exec 3>&1` clobbers whatever the caller had on fd 3, and `exec 3>&-` then
# CLOSES it rather than restoring it. Nothing invokes this script that way
# today, but the automatic form costs nothing and cannot.
GH_RC=0
exec {gh_out}>&1
GH_STDERR="$(gh api --silent -X POST "repos/$REPO/issues/$PR/labels" -f "labels[]=$LABEL" 2>&1 1>&"$gh_out")" || GH_RC=$?
exec {gh_out}>&-

# Re-emitted on BOTH paths, before anything is decided about it. Capturing gh's
# stderr in order to answer ONE failure must not silently eat what it says the
# rest of the time: gh writes to stderr on SUCCESS too -- the
# `A new release of gh is available` notice, deprecation and auth-scope warnings
# -- and swallowing those would be this change committing the same offence it
# exists to fix, one path over.
if [[ -n "$GH_STDERR" ]]; then
  printf '%s\n' "$GH_STDERR" >&2
fi

if (( GH_RC != 0 )); then
  echo "error: label add failed (exit $GH_RC)" >&2

  # The REST route names this cause exactly: `Label does not exist` (HTTP 404).
  # By this line the label has already cleared the ceiling check above, so the
  # over-50-characters cause is RULED OUT and what is left is a dynamic-value
  # label nobody has created yet. Create it and retry ONCE. This overturns the
  # earlier "print the command, never create on demand" stance: a label is a
  # reversible, mechanical mutation (`gh label delete` undoes it), the
  # `coord:stacked-on=#<n>` namespace already carries one label per stacked PR
  # by design, and stopping an autonomous session on it was costing a
  # dependency edge every time [policy: do-reversible-mechanical-work].
  if [[ "$GH_STDERR" == *"Label does not exist"* ]]; then
    echo "       \"$LABEL\" does not exist in $REPO yet -- creating it (${#LABEL}/$GH_LABEL_MAX chars)" >&2
    if ! gh label create "$LABEL" --repo "$REPO" --color 0E8A16 \
         --description "coord merge-train label (set by coord-pr-label)"; then
      echo "error: gh label create failed for \"$LABEL\"" >&2
      exit 3
    fi
    GH_RC=0
    exec {gh_out}>&1
    GH_STDERR="$(gh api --silent -X POST "repos/$REPO/issues/$PR/labels" -f "labels[]=$LABEL" 2>&1 1>&"$gh_out")" || GH_RC=$?
    exec {gh_out}>&-
    if [[ -n "$GH_STDERR" ]]; then
      printf '%s\n' "$GH_STDERR" >&2
    fi
    if (( GH_RC != 0 )); then
      echo "error: label add failed after create (exit $GH_RC)" >&2
      exit 3
    fi
  else
    exit 3
  fi
fi
# step1_ok <read-note> -- the step-1 ok line, worded by what the pre-POST read
# established: an add this run made, a label that was already there, or (the
# pre-POST read failed) presence only.
step1_ok() {
  # On the retry arm a label that read present BEFORE the POST then absent
  # after it was removed and put back -- likely by this POST -- so "changed
  # nothing" is not established there: UNKNOWN.
  if [[ "$PRE_ADD_PRESENT" == 1 && -n "$1" ]]; then
    echo "ok: \"$LABEL\" is on $REPO#$PR (read back on GitHub: present$1; whether this run's add changed it is UNKNOWN -- it read present before the POST and absent after it)"
    return 0
  fi
  case "$PRE_ADD_PRESENT" in
    # Present before and after: whether this POST changed anything in between
    # (a peer removal it undid) is not read, so it is not claimed.
    1) echo "ok: \"$LABEL\" was already on $REPO#$PR (read back on GitHub: present before the POST and after it$1)" ;;
    0) echo "ok: gh added label \"$LABEL\" to $REPO#$PR (read back on GitHub: present$1)" ;;
    *) echo "ok: \"$LABEL\" is on $REPO#$PR (read back on GitHub: present$1; whether this run's add changed it is UNKNOWN -- the labels could not be read before the POST)" ;;
  esac
}

# gh's exit 0 is GitHub ACCEPTING the add; whether the label is ON the PR is read.
gh_label_state
case "$GL_STATE" in
  present) step1_ok "" ;;
  absent)
    # GitHub's read path can briefly lag a write it just accepted: read once
    # more before treating "absent" as anything.
    _rb_wait="${COORD_PR_LABEL_READBACK_RETRY_SECS:-2}"
    [[ "$_rb_wait" =~ ^[0-9]{1,2}(\.[0-9]+)?$ ]] || _rb_wait=2   # at most 99 s
    sleep "$_rb_wait"
    gh_label_state
    case "$GL_STATE" in
      present) step1_ok ", on a second read" ;;
      absent) label_gone_exit "right after the add" 3 ;;
      *) echo "error: the PR's labels could not be READ back on a second read; whether \"$LABEL\" is on $REPO#$PR is UNKNOWN. Nothing was sent to coord." >&2
         exit "$RC_GH_READBACK_UNKNOWN" ;;
    esac ;;
  *) echo "error: GitHub accepted the add, but the PR's labels could not be READ BACK, so whether" >&2
     echo "       \"$LABEL\" is on $REPO#$PR is UNKNOWN; nothing was sent to coord. Read it with" >&2
     echo "       gh api repos/$REPO/issues/$PR/labels --jq '.[].name'" >&2
     exit "$RC_GH_READBACK_UNKNOWN" ;;
esac

# ----- step 2: coord-side ingest hook ----------------------------------------
#
# WRONG-TENANT GUARD (coord finding for 2026-09-23; same class as
# qontinui-claude-config#1104 in handoff-stuck-pr.sh). `POST /pr-merge/labels`
# carries no credential: coord writes the row under the tenant of
# QONTINUI_AGENT_ID's `coord.agent_worktrees` row. On a device bound to several
# tenants that row is frequently stamped with the WRONG one -- an anonymous
# allocate that names no tenant resolves to the device's legacy pointer (coord
# `agent_worktrees::resolve_device_tenant`, P5a still `shadow`) -- and coord's
# own ownership check (`labels_routes::resolve_ingest_tenant`,
# COORD_LABEL_INGEST_OWNERSHIP_MODE) defaults to `shadow`, which meters the
# disagreement and writes under the inherited tenant anyway. Measured
# 2026-09-23: two `coord:stacked-on=` rows written under meryts-2-0 (b3ecb579)
# for qontinui/* PRs, and every cross-repo `upstream-of` / `downstream-of`
# refused as "not registered to this tenant".
#
# So before the real write, this step PROVES the write tenant owns $REPO:
#   2a. a probe -- the same POST with `labels: []` in `merge` mode, which writes
#       and deletes no pr_labels row (it does re-run coord's dependency-edge
#       resync for the PR, which may prune an edge that is already stale) -- reads back the tenant coord
#       would write under (the response's `tenant_id`);
#   2b. a device credential FOR that tenant (a static token whose `tenant_id`
#       claim is that tenant, else POST /agents/credential naming it; a minted
#       token claiming any other tenant is rejected, never used) asks
#       `GET /pr-merge/<owner%2Fname>/0/author-session` (lib/coord-tenant-credential.sh
#       `ctc_prove_tenant`), which answers 200 -- naming the repo -- only when
#       the caller's tenant owns the repo, for ANY pr number, and 404 otherwise
#       (coord `pr_merge::get_author_session` checks ownership before the PR).
#       gh has just proven the repo exists, so a 404 REFUTES ownership.
# Proven -> the real POST. Refuted, or anything that is not a proof (no device
# id, no credential for that tenant, a 401/5xx/transport failure) -> the coord
# row is WITHHELD and the script exits 5 saying which. That is the fail-closed
# direction: the GitHub label is the canonical copy, it is already applied, and
# coord's merge ordering reads the dependency edge from it; a wrong-tenant row
# is what does harm. A probe answered with a well-formed body (`written` and
# `rejected` present) whose `tenant_id` KEY is absent means coord's `enforce`
# arm re-tenanted the write itself (the field is omitted exactly then), so
# coord made the ownership decision and 2b is skipped. Any other body -- empty,
# non-JSON, a null tenant_id -- is UNKNOWN and withholds.

TMPD="$(mktemp -d)" || { echo "error: mktemp -d failed" >&2; exit 4; }
trap 'rm -rf "$TMPD"' EXIT
HTTP_CONNECT_TIMEOUT="${COORD_PR_LABEL_CONNECT_TIMEOUT:-5}"
HTTP_TIMEOUT="${COORD_PR_LABEL_HTTP_TIMEOUT:-20}"
RC_WITHHELD=5

# A native curl opens -o itself; on an MSYS box the POSIX path must cross as a
# Windows one -- the same helper handoff-stuck-pr.sh / coord-revive use.
curl_path() { if command -v cygpath >/dev/null 2>&1; then cygpath -w "$1"; else printf '%s' "$1"; fi; }

is_uuid() {
  local re='^[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}$'
  [[ "$1" =~ $re ]]
}

# The credential and the ownership proof come from the ONE shared owner-tenant
# library (scripts/lib/coord-tenant-credential.sh, vendored beside this script
# as lib/ and pinned byte-identical by set-label-selftest.sh): a token is staged
# only when its tenant_id claim IS the write tenant, a mint that ignores
# tenant_id is rejected, and a non-https non-loopback coord gets no credential.
# Plan 2026-09-23-ccfg-scripts-mint-device-credentials-with-no-tenant, Phase 1b.
_sl_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [ -r "$_sl_dir/lib/coord-tenant-credential.sh" ]; then _sl_ctc="$_sl_dir/lib/coord-tenant-credential.sh"
else _sl_ctc="$_sl_dir/../../../scripts/lib/coord-tenant-credential.sh"; fi
CTC_OK=0
# shellcheck source=lib/coord-tenant-credential.sh
[ -r "$_sl_ctc" ] && . "$_sl_ctc" && declare -F ctc_prove_tenant >/dev/null 2>&1 && CTC_OK=1
export CTC_TMP="$TMPD" CTC_COORD_URL="$COORD_URL" CTC_TIMEOUT="$HTTP_TIMEOUT" CTC_CONNECT_TIMEOUT="$HTTP_CONNECT_TIMEOUT"

# post_labels <labels-json-array> -> POSTs to /pr-merge/labels; sets POST_CODE
# (000 on a transport failure) and POST_BODY.
post_labels() {
  local payload
  payload="$(H_AGENT="$QONTINUI_AGENT_ID" H_REPO="$REPO" H_PR="$PR" H_LABELS="$1" python3 -c '
import json, os
print(json.dumps({
    "agent_id": os.environ["H_AGENT"],
    "repo": os.environ["H_REPO"],
    "pr_number": int(os.environ["H_PR"]),
    "labels": json.loads(os.environ["H_LABELS"]),
    "mode": "merge",
}))')"
  : > "$TMPD/post.json"
  POST_CODE="$(curl -sS -o "$(curl_path "$TMPD/post.json")" -w '%{http_code}' \
    --connect-timeout "$HTTP_CONNECT_TIMEOUT" -m "$HTTP_TIMEOUT" \
    -X POST "$COORD_URL/pr-merge/labels" -H "Content-Type: application/json" \
    -d "$payload" 2>/dev/null)" || POST_CODE="000"
  POST_CODE="${POST_CODE:-000}"
  POST_BODY="$(cat "$TMPD/post.json" 2>/dev/null || true)"
}

# json_field <field> -> reads $POST_BODY; prints the field, or nothing.
json_field() {
  printf '%s' "$POST_BODY" | H_F="$1" python3 -c 'import json,os,sys
try: d=json.load(sys.stdin)
except Exception: sys.exit(0)
v=d.get(os.environ["H_F"]) if isinstance(d, dict) else None  # envelope-ok: the /pr-merge/labels response body, read field by field
if isinstance(v, list): print(len(v))
elif v is not None: print(v)' 2>/dev/null || true
}

# probe_tenant -> reads $POST_BODY: `tenant:<value>` when the key is present
# and a string, `absent` when the body is a well-formed label-set response
# with NO tenant_id key (coord's enforce arm re-tenanted), `bad` otherwise.
probe_tenant() {
  printf '%s' "$POST_BODY" | python3 -c 'import json,sys
try: d=json.load(sys.stdin)
except Exception: print("bad"); sys.exit(0)
if not isinstance(d, dict) or "written" not in d or "rejected" not in d: print("bad"); sys.exit(0)  # envelope-ok: the /pr-merge/labels response body
if "tenant_id" not in d: print("absent"); sys.exit(0)
v=d["tenant_id"]
print("tenant:"+v if isinstance(v,str) and v else "bad")' 2>/dev/null || echo bad
}

# non_2xx_exit -> the shared report for a non-2xx /pr-merge/labels answer.
non_2xx_exit() {
  echo "error: coord ingest returned HTTP $POST_CODE — body: $POST_BODY" >&2
  if [[ "$POST_BODY" == *tenant_resolution_failed* ]]; then
    echo "       QONTINUI_AGENT_ID must be an agent id coord knows (an agent_worktrees" >&2
    echo "       row, e.g. an ~/.qontinui/agent-runs/<uuid> id) — a session id or gate" >&2
    echo "       registered_by id does NOT resolve to a tenant." >&2
  fi
  if [[ "$POST_BODY" == *repo_not_owned_by_tenant* ]]; then
    echo "       coord's own ownership check (enforce) refused: no single tenant this" >&2
    echo "       agent's device is bound to owns $REPO. No row was written." >&2
    echo "       the GitHub label read back present at step 1 (canonical); merge ordering reads it from GitHub." >&2
    exit "$RC_WITHHELD"
  fi
  echo "       the GitHub label read back present at step 1 (canonical); coord.pr_labels is out of sync" >&2
  echo "       until the reconciler ingests the GitHub label event." >&2
  exit 4
}

withhold() { # <why>
  echo "WITHHELD: coord.pr_labels row NOT written -- $1" >&2
  echo "       the GitHub label read back present at step 1 (canonical), and coord's merge ordering reads" >&2
  echo "       the dependency edge from the GitHub label, so nothing is lost by withholding." >&2
  echo "       To also record the coord_skill row, use a QONTINUI_AGENT_ID allocated under the" >&2
  echo "       tenant that owns $REPO (a wrong-tenant row is what this guard exists to prevent)." >&2
  exit "$RC_WITHHELD"
}

echo "step 2/3: probe the tenant coord would write under (POST $COORD_URL/pr-merge/labels, labels=[] -- writes no pr_labels row)"
post_labels '[]'
if [[ "$POST_CODE" == 000 ]]; then
  echo "error: POST $COORD_URL/pr-merge/labels failed (coord unreachable?)" >&2
  echo "       the GitHub label read back present at step 1; reconciler will eventually pick it up." >&2
  exit 4
fi
[[ "$POST_CODE" == 2* ]] || non_2xx_exit
PROBE="$(probe_tenant)"
WRITE_TENANT=""
case "$PROBE" in
  tenant:*) WRITE_TENANT="${PROBE#tenant:}"; WRITE_TENANT="${WRITE_TENANT,,}" ;;
  absent) : ;;
  *) withhold "the probe answered HTTP $POST_CODE with a body that is not a label-set response ($(printf '%s' "$POST_BODY" | head -c 200)); the write tenant is UNKNOWN" ;;
esac
OWNER_NOTE=""
if [[ "$PROBE" == absent ]]; then
  OWNER_NOTE="coord derived the tenant from repo ownership itself (the probe echoed no tenant_id: COORD_LABEL_INGEST_OWNERSHIP_MODE=enforce re-tenanted it)"
elif ! is_uuid "$WRITE_TENANT"; then
  withhold "the probe answered tenant_id '$WRITE_TENANT', which is not a uuid; the write tenant is UNKNOWN"
elif [ "$CTC_OK" != 1 ]; then
  withhold "ownership of $REPO by the write tenant $WRITE_TENANT is UNKNOWN: the owner-tenant library ($_sl_ctc) is not usable"
else
  ctc_prove_tenant "$WRITE_TENANT" "$REPO"
  BEARER_SRC="$CTC_BEARER_SRC"
  case "$CTC_STATE:$CTC_DOOR_CODE" in
    proven:*) OWNER_NOTE="proven: tenant $WRITE_TENANT owns $REPO (author-session door answered 200, bearer=$BEARER_SRC)" ;;
    refuted:*) withhold "the write tenant $WRITE_TENANT does NOT own $REPO as coord knows it (author-session door answered 404 under a token claiming it, bearer=$BEARER_SRC; coord answers the same 404 for a repo it has not registered). Most likely QONTINUI_AGENT_ID's worktree row carries the wrong tenant -- the multi-tenant-device defect" ;;
    *:) withhold "ownership of $REPO by the write tenant $WRITE_TENANT is UNKNOWN: $CTC_NOTE" ;;
    *:bad) withhold "ownership of $REPO by the write tenant $WRITE_TENANT is UNKNOWN: the author-session door answered 200 about a DIFFERENT repo (bearer=$BEARER_SRC), which proves nothing about $REPO" ;;
    *)  withhold "ownership of $REPO by the write tenant $WRITE_TENANT is UNKNOWN: the author-session door answered HTTP $CTC_DOOR_CODE (bearer=$BEARER_SRC)" ;;
  esac
fi
echo "ok: owner check: $OWNER_NOTE"

echo "step 3/3: POST $COORD_URL/pr-merge/labels \"$LABEL\""
post_labels "$(H_L="$LABEL" python3 -c 'import json,os; print(json.dumps([os.environ["H_L"]]))')"
if [[ "$POST_CODE" == 000 ]]; then
  echo "error: POST $COORD_URL/pr-merge/labels failed (coord unreachable?)" >&2
  echo "       the GitHub label read back present at step 1; reconciler will eventually pick it up." >&2
  exit 4
fi
[[ "$POST_CODE" == 2* ]] || non_2xx_exit

TENANT_ID="$(json_field tenant_id)"; TENANT_ID="${TENANT_ID:-?}"
WRITTEN="$(json_field written)"; WRITTEN="${WRITTEN:-0}"
REJECTED="$(json_field rejected)"; REJECTED="${REJECTED:-0}"

if [[ "$REJECTED" != "0" ]]; then
  echo "error: coord rejected the label — body: $POST_BODY" >&2
  exit 4
fi

if [[ "$WRITTEN" == "0" ]]; then
  echo "error: coord wrote no pr_labels row (written=0, nothing rejected?) — body: $POST_BODY" >&2
  exit 4
fi

# The write must land where the probe said it would. A different tenant here
# means the agent row changed between the two calls; say so rather than print
# an unqualified ok.
if [[ -n "$WRITE_TENANT" && "$TENANT_ID" != "?" && "${TENANT_ID,,}" != "$WRITE_TENANT" ]]; then
  echo "error: coord wrote under tenant $TENANT_ID, not the proven $WRITE_TENANT — body: $POST_BODY" >&2
  echo "       A coord_skill row for \"$LABEL\" on $REPO#$PR now EXISTS under tenant $TENANT_ID" >&2
  echo "       (the agent row changed between probe and write). Re-run set-label.sh with a" >&2
  echo "       QONTINUI_AGENT_ID it HAS proven for $REPO: its upsert moves the row to that tenant," >&2
  echo "       keeps the GitHub label and reads the row back. For a bare-repo dep label, read the" >&2
  echo "       PR's rows: two owner-qualified rows for the same <repo>#<n> mean the re-run wrote a" >&2
  echo "       second row rather than moving the first. Otherwise, exit 0 or 6 there means nothing" >&2
  echo "       needs removing. Do NOT retract it with replace mode: it removes the label from" >&2
  echo "       coord and, for an owner-qualified label, from GitHub too. Report it." >&2
  exit 4
fi

# ----- read-back: coord.pr_labels is READ, not inferred from the 200 ---------
#
# Plan 2026-09-10-coord-pr-labels-have-no-agent-read-door, Phase 3. A 2xx with
# `written >= 1` is coord's claim about its own write; served policy makes the
# read-back mandatory (coordination's lost-write doctrine), and until coord grew
# `GET /coord/agent-pr-labels` this write had no door to read it through at all.
# Three answers, and they are deliberately THREE exits, not two:
#
#   * 200 listing the label           -> the `ok:` line, naming the read-back. exit 0
#   * 200 NOT listing it              -> a CONTRADICTION: coord said written=N
#                                        and its own read door disagrees.      exit 4
#   * anything else -- 000, 401, 404, 5xx, an unparseable body, no credential
#     that could be staged            -> written but read-back UNKNOWN.        exit 6
#
# 4 and 6 are kept apart because their remedies are opposite: a contradiction
# is a coord defect to report with the body in hand, while an UNKNOWN is a
# question to ask again later -- and folding it into 4 would file a coord bug
# every time the door was merely unreachable. 6 NEVER prints `ok:`.
#
# 404 is UNKNOWN, not "absent", for two reasons. The door answers 404 for a
# repo the caller's tenant does not own, the same 404 as an unregistered repo
# (it cannot leak cross-tenant existence) -- and the owner check above has just
# PROVEN this tenant owns it, so that arm is unlikely. The likelier arm is a
# running coord that PREDATES the read door, where the route does not exist and
# 404s for everyone. Neither is evidence about the row.
#
# The read is keyed on the tenant the write was proven under, with the same
# credential cascade (and, for a minted token, the same token) as the owner
# check. When the probe echoed no tenant (coord's `enforce` arm chose the tenant
# itself) the POST's own `tenant_id` is used if it names one; if neither does,
# no credential can be scoped to the read and the answer is UNKNOWN, not a
# guess. The door itself does not filter rows by tenant -- ownership is its
# gate -- so any owner's credential reads the whole set for the PR.
#
# A bare-repo dep label (`coord:downstream-of=qontinui-web#9`) is STORED in its
# canonical owner-qualified form (coord `labels_routes::canonicalize_dep_label`),
# so for that shape a row `coord:<key>=<owner>/<repo>#<n>` also counts as the
# label, and the ok line names the stored spelling. Matching only the raw input
# would report every such write as a contradiction.
RC_READBACK_UNKNOWN=6

readback_unknown() { # <reason>
  echo "error: written but read-back UNKNOWN: $1" >&2
  echo "       coord answered written=$WRITTEN (tenant_id=$TENANT_ID) for \"$LABEL\" on $REPO#$PR, but" >&2
  echo "       whether coord.pr_labels now carries it could not be READ, so this is not an ok." >&2
  echo "       The GitHub label read back present at step 1 (canonical). Re-ask later rather than re-send: the" >&2
  echo "       write is an upsert, so a re-send is harmless but cannot answer the question --" >&2
  echo "       GET $COORD_URL/coord/agent-pr-labels?repo=$REPO&pr_number=$PR under a device JWT" >&2
  echo "       for the owning tenant, or the \`labels\` field of coord_pr_status." >&2
  exit "$RC_READBACK_UNKNOWN"
}

# readback_verdict -> reads $RB_BODY; prints one line:
#   `present <source> <stored-name>`  the label (or its canonical form) is listed
#   `absent <count>`                  a well-formed answer that does not list it
#   `bad <why>`                       anything that is not a well-formed answer
readback_verdict() {
  printf '%s' "$RB_BODY" | H_LABEL="$LABEL" H_PR="$PR" python3 -c '
import json, os, re, sys
try:
    d = json.load(sys.stdin)  # envelope-ok: the GET /coord/agent-pr-labels body, validated field by field below
except Exception:
    print("bad body is not JSON"); sys.exit(0)
if not isinstance(d, dict):
    print("bad body is not a JSON object"); sys.exit(0)
rows = d.get("labels")  # envelope-ok: the agent-pr-labels body; a missing or non-list value is reported as bad, never as absent
if not isinstance(rows, list):
    print("bad body carries no labels list"); sys.exit(0)
pr = d.get("pr_number")  # envelope-ok: the agent-pr-labels body echo, checked against the PR asked about
if pr is not None and str(pr) != str(int(os.environ["H_PR"])):
    print("bad body answers pr_number %s, not the PR asked about" % pr); sys.exit(0)
want = os.environ["H_LABEL"]
alt = None
m = re.fullmatch(r"coord:(upstream-of|downstream-of|stacked-on)=([^/#]+)#(.+)", want)
if m:
    alt = re.compile(r"coord:%s=[^/#]+/%s#%s" % (re.escape(m.group(1)), re.escape(m.group(2)), re.escape(m.group(3))))
names = []
for r in rows:
    if not isinstance(r, dict) or not isinstance(r.get("name"), str):  # envelope-ok: one agent-pr-labels row
        print("bad a labels entry has no string name"); sys.exit(0)
    names.append((r["name"], r.get("source")))  # envelope-ok: one agent-pr-labels row
hit = [x for x in names if x[0] == want] or ([x for x in names if alt.fullmatch(x[0])] if alt else [])
if hit:
    src = hit[0][1] if isinstance(hit[0][1], str) and hit[0][1] else "?"
    print("present %s %s" % (src, hit[0][0]))
else:
    print("absent %d" % len(names))
' 2>/dev/null || echo "bad the body could not be parsed"
}

READ_TENANT="$WRITE_TENANT"
if [[ -z "$READ_TENANT" && "$TENANT_ID" != "?" ]] && is_uuid "$TENANT_ID"; then
  READ_TENANT="${TENANT_ID,,}"
fi
echo "read-back: GET $COORD_URL/coord/agent-pr-labels?repo=$REPO&pr_number=$PR"
if [[ -z "$READ_TENANT" ]]; then
  readback_unknown "coord chose the write tenant itself (enforce) and echoed none on the probe or the write, so no credential can be scoped to the read"
fi
if [ "$CTC_OK" != 1 ]; then
  readback_unknown "the owner-tenant library ($_sl_ctc) is not usable, so no credential can be staged for the read"
fi
# The library caches a mint per tenant under $CTC_TMP, so a credential it minted
# for the owner check is re-staged here as mint(cached), not minted again. It
# also refuses a coord that is neither https nor loopback (rejected(...)).
BEARER_SRC="$(ctc_stage_for_tenant "$READ_TENANT")"
case "$BEARER_SRC" in
  rejected*) readback_unknown "no credential for tenant $READ_TENANT could be staged (${BEARER_SRC#rejected})" ;;
esac
# rb_read -> RB_CODE; the read-back GET under the staged bearer.
rb_read() {
  : > "$TMPD/readback.json"
  RB_CODE="$(curl -sS -G -o "$(curl_path "$TMPD/readback.json")" -w '%{http_code}' \
    --connect-timeout "$HTTP_CONNECT_TIMEOUT" -m "$HTTP_TIMEOUT" \
    -H "@$(curl_path "$TMPD/bearer.hdr")" \
    --data-urlencode "repo=$REPO" --data-urlencode "pr_number=$PR" \
    "$COORD_URL/coord/agent-pr-labels" 2>/dev/null)" || RB_CODE="000"
  RB_CODE="${RB_CODE:-000}"
}
rb_read
# Coord refused the local runner's token: forget it (the library then refuses
# the runner rung for this tenant) and re-stage ONCE, which reaches the
# per-binding door, then the mint -- the same retry the library's own walkers
# make.
if [ "$RB_CODE" = 401 ] && [[ "$BEARER_SRC" == runner* ]]; then
  ctc_drop_runner_token "$READ_TENANT" "coord answered 401 to the local runner's token for tenant $READ_TENANT"
  RB_SRC2="$(ctc_stage_for_tenant "$READ_TENANT")"
  case "$RB_SRC2" in
    rejected*) BEARER_SRC="runner(401)→$RB_SRC2" ;;
    *) BEARER_SRC="runner(401)→$RB_SRC2"; rb_read ;;
  esac
fi
rm -f "$TMPD/bearer.hdr"
RB_BODY="$(cat "$TMPD/readback.json" 2>/dev/null || true)"
RB_SNIP="$(printf '%s' "$RB_BODY" | head -c 300)"

case "$RB_CODE" in
  200) : ;;
  000) readback_unknown "the read door did not answer (coord unreachable, bearer=$BEARER_SRC)" ;;
  401) readback_unknown "the read door answered HTTP 401 to a token claiming tenant $READ_TENANT (bearer=$BEARER_SRC) -- body: $RB_SNIP" ;;
  404)
    if [[ "$OWNER_NOTE" == proven:* ]]; then
      readback_unknown "the read door answered HTTP 404 (bearer=$BEARER_SRC). Most likely the running coord PREDATES GET /coord/agent-pr-labels, whose route then does not exist; the door's own 404 for a repo this tenant does not own is the other arm, and the owner check above proved the opposite -- body: $RB_SNIP"
    else
      readback_unknown "the read door answered HTTP 404 (bearer=$BEARER_SRC). Either the running coord PREDATES GET /coord/agent-pr-labels, or tenant $READ_TENANT does not own $REPO -- ownership was NOT proven on this path (the tenant came from coord's write response, not the owner check), so the two are indistinguishable here -- body: $RB_SNIP"
    fi ;;
  *)   readback_unknown "the read door answered HTTP $RB_CODE (bearer=$BEARER_SRC) -- body: $RB_SNIP" ;;
esac

RB_VERDICT="$(readback_verdict)"
case "$RB_VERDICT" in
  present\ *)
    RB_REST="${RB_VERDICT#present }"
    RB_SOURCE="${RB_REST%% *}"
    RB_NAME="${RB_REST#* }"
    RB_AS=""
    if [[ "$RB_NAME" != "$LABEL" ]]; then RB_AS=", stored as \"$RB_NAME\""; fi
    # The ok line is a claim about GitHub too, and coord's strip can land after
    # step 1's read -- so GitHub is read again rather than that answer reused.
    gh_label_state
    case "$GL_STATE" in
      absent) label_gone_exit "after the coord write" 3 $'\n       coord DOES carry a coord_skill row for it (read back present above).' ;;
      unknown)
        echo "error: coord recorded \"$LABEL\" (read back present), but re-reading the PR's labels on" >&2
        echo "       GitHub failed, so whether it is still on $REPO#$PR is UNKNOWN. Not an ok." >&2
        exit "$RC_GH_READBACK_UNKNOWN" ;;
    esac
    echo "ok: coord recorded label \"$LABEL\" in pr_labels (tenant_id=$TENANT_ID, written=$WRITTEN) (read back: present, source=$RB_SOURCE$RB_AS; on GitHub: present)"
    ;;
  absent\ *)
    # coord drops its row when it strips a stale label from GitHub, so a row
    # missing here may be that strip rather than a lost write: ask GitHub first.
    gh_label_state
    case "$GL_STATE" in
      absent) label_gone_exit "after the coord write (and coord's row is gone too)" 3 ;;
      unknown)
        echo "error: coord said written=$WRITTEN for \"$LABEL\" on $REPO#$PR and its read door does not list it," >&2
        echo "       and re-reading the PR's labels on GitHub failed -- so whether coord stripped the label" >&2
        echo "       (by design) or lost the write is UNKNOWN. Not an ok, and not yet a contradiction." >&2
        echo "       write body: $POST_BODY" >&2
        echo "       read body:  $RB_BODY" >&2
        exit "$RC_GH_READBACK_UNKNOWN" ;;
    esac
    echo "error: CONTRADICTION -- coord said written=$WRITTEN for \"$LABEL\" on $REPO#$PR, but its read door" >&2
    echo "       (GET /coord/agent-pr-labels, HTTP 200, ${RB_VERDICT#absent } label(s) listed) does not list it." >&2
    echo "       This is a coord defect, not a transient: report it with both bodies." >&2
    echo "       write body: $POST_BODY" >&2
    echo "       read body:  $RB_BODY" >&2
    echo "       On GitHub the label reads $GL_STATE on a fresh read." >&2
    exit 4
    ;;
  *)
    readback_unknown "the read door answered HTTP 200 with a body that is not a label list (${RB_VERDICT#bad }) -- body: $RB_SNIP"
    ;;
esac
