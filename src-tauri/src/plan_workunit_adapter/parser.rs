//! Pure markdown -> work-unit parser (Phase 1).
//!
//! IO-free. Turns one plan markdown file's `(slug, source_path, body)` into a
//! [`ParsedWorkUnit`]: slug, title, an **opaque** status, the declared
//! dependency edges, and the phase structure as sub-units.
//!
//! ## Relationship to coord's old parser
//!
//! This is a port + enrichment of coord's `plan_ingest_worker::parse_plan`
//! (`qontinui-coord/src/plan_ingest_worker.rs`). Two deliberate differences:
//!
//! 1. **Status is opaque.** coord normalized the parsed status against a fixed
//!    `PLAN_STATUS_VOCAB` and could drop an unknown stamp to a fallback token.
//!    Here the convention's phrase list is used ONLY to *tokenize* a multi-word
//!    stamp (so `IN PROGRESS 2026-06-19.` resolves to `in_progress`, not the
//!    first token `in`); an unrecognized stamp is kept verbatim (lowercased +
//!    underscore-joined) rather than rejected, matching the opaque-status model
//!    of the coord work-unit API this adapter pushes to. Seeding
//!    [`PlanConvention::operator_default`] with exactly coord's vocabulary
//!    yields byte-identical status output to coord's parser for every known
//!    status — the property the future parity proof relies on.
//! 2. **Richer projection.** We also extract [`ParsedWorkUnit::depends_on`]
//!    (the canonical `Depends-On:` edges) and [`ParsedWorkUnit::phases`] (one
//!    sub-unit per declared phase — see [`detect_phases`]), which coord discarded.
//!    Lettered arm-A phases (`### Phase A:`, `### Phase C1 —`) are carried
//!    separately as [`ParsedWorkUnit::phase_labels`], and a phase TITLE neither
//!    grammar reads (`### Phase Two —`) as [`ParsedWorkUnit::phases_undeclared`]
//!    (plan `2026-11-09-lettered-phase-headings-never-reach-coords-phase-declaration`,
//!    D1 and D3).

use once_cell::sync::Lazy;
use regex::Regex;

/// The operator's markdown convention, supplied as configuration rather than
/// baked into fleet semantics. Today it carries the set of known lifecycle
/// status phrases used to *tokenize* (never reject) a status stamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanConvention {
    /// Lowercase status phrases, longest-match-wins. Multi-word phrases (e.g.
    /// `"in progress"`) MUST be present so a stamp like `IN PROGRESS 2026-...`
    /// tokenizes to the whole phrase instead of the first word.
    pub status_phrases: Vec<String>,
}

impl PlanConvention {
    /// The operator's current plan-markdown convention. The phrase set mirrors
    /// coord's `PLAN_STATUS_VOCAB` (plus `implemented`, which the operator uses
    /// for "built, PRs open, not yet on main") so known statuses parse
    /// identically to coord's ingest.
    pub fn operator_default() -> Self {
        Self {
            status_phrases: [
                "draft",
                "vetted",
                "in progress",
                "shipped",
                "partial",
                "not started",
                "superseded",
                "obsolete",
                "implemented",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        }
    }
}

impl Default for PlanConvention {
    fn default() -> Self {
        Self::operator_default()
    }
}

/// One phase of a plan, projected to a work sub-unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPhase {
    /// The phase number the plan declares (heading, bold line, list item or
    /// phase-table row — see [`detect_phases`]).
    pub index: u32,
    /// The phase's name: bold-span content, heading line, list-item text or
    /// the phase-table row's second cell, trimmed of markers.
    pub name: String,
}

/// One LETTERED phase of a plan — `### Phase A:`, `**Phase C1 — x**` — read
/// only at arm A of [`detect_phases`] (plan
/// `2026-11-09-lettered-phase-headings-never-reach-coords-phase-declaration`, D1).
///
/// A label keeps its spelling (`A`, `C1`) and is never mapped to a number:
/// mapping would invent a numbering the plan does not declare. It travels to
/// coord in its own metadata key, `phase_labels`, never inside `phases` (D2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLabelPhase {
    /// The label as written: one capital letter, then optional digits.
    pub label: String,
    /// The phase's name, ranked exactly as a numeric arm-A name is.
    pub name: String,
}

/// The cap on [`ParsedWorkUnit::phases_undeclared`]: enough to make the
/// declaration read partial, without letting one odd plan grow the key.
pub const PHASES_UNDECLARED_CAP: usize = 16;

/// Everything [`detect_phases`] reads off a plan body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DetectedPhases {
    /// Numeric phases (arms A-D), deduped by index.
    pub phases: Vec<ParsedPhase>,
    /// Lettered phases (arm A only), deduped by label.
    pub labels: Vec<ParsedLabelPhase>,
    /// Phase-title tokens neither grammar reads (arm A only), deduped and
    /// capped at [`PHASES_UNDECLARED_CAP`].
    pub undeclared: Vec<String>,
}

/// One pull-request reference named in a plan's status blockquote.
///
/// Serialized verbatim into work-unit `metadata.file_pr_refs` as
/// `{"repo": …, "pr_number": …}`. `repo` is exactly as the plan wrote it —
/// `owner/name` from a GitHub URL or an `owner/name#n` ref, or a bare `name`
/// from `name#n`. Resolving a bare name to its owner is coord's job
/// (`repo_resolve::resolve_repo`), not the parser's: guessing an owner here
/// would turn an unresolvable name into a confident wrong one. Plan
/// `2026-09-20-coord-reads-a-clean-not-delivered-for-work-that-landed-without-a-plan-trailer`
/// Phase 4.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PrRef {
    /// `owner/name` or bare `name`, as written.
    pub repo: String,
    /// The PR number — always `> 0`.
    pub pr_number: u32,
}

/// The pure result of parsing a plan markdown file. No IO, no clock, no env.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedWorkUnit {
    /// Slug — supplied by the caller (derived from the filename, not the body).
    pub slug: String,
    /// First `# ` H1, if any.
    pub title: Option<String>,
    /// Opaque status: lowercased + underscore-joined. Defaults to `"draft"`
    /// when no `> **Status:` stamp is present. Never rejected against a vocab.
    pub status: String,
    /// Canonical `Depends-On:` plan stems from the status blockquote, deduped
    /// and order-preserving.
    pub depends_on: Vec<String>,
    /// The plan's `Area:` from the status blockquote, when it satisfies coord's
    /// kebab grammar — pushed as work-unit `metadata.area`. `None` when absent
    /// or rejected; see [`extract_area`].
    pub area: Option<String>,
    /// Why a status-block area declaration was rejected, when one was. Carried
    /// rather than logged here so the parse stays pure; every loop that pushes
    /// work units warns about it, through `trigger::warn_if_header_rejected`.
    pub area_rejected: Option<HeaderRejection>,
    /// The plan's `Initiative-Item:` from the status blockquote — the key of the
    /// initiative `in_scope` entry this plan serves — pushed as work-unit
    /// `metadata.initiative_item`. Same grammar and rules as `area`; see
    /// [`extract_initiative_item`].
    pub initiative_item: Option<String>,
    /// Why a status-block initiative-item declaration was rejected, when one
    /// was. Same carry-don't-log rule as `area_rejected`.
    pub initiative_item_rejected: Option<HeaderRejection>,
    /// Pull-request references the status blockquote names — the plan file's
    /// own delivery CLAIM, deduped and in document order. Pushed as work-unit
    /// `metadata.file_pr_refs`; see [`extract_pr_refs`].
    pub pr_refs: Vec<PrRef>,
    /// Phase structure -> sub-units, in document order, deduped by index.
    pub phases: Vec<ParsedPhase>,
    /// Lettered arm-A phases (`Phase A`, `Phase C1`), in document order,
    /// deduped by label — pushed as work-unit `metadata.phase_labels`. Never
    /// mapped onto `phases`; see [`ParsedLabelPhase`].
    pub phase_labels: Vec<ParsedLabelPhase>,
    /// Arm-A phase-title tokens that neither the numeric nor the label grammar
    /// reads (`Phase Two —`, `Phase II:`), deduped, capped at
    /// [`PHASES_UNDECLARED_CAP`] — pushed as work-unit
    /// `metadata.phases_undeclared`, so coord reads the declaration as PARTIAL
    /// rather than complete (plan D3).
    pub phases_undeclared: Vec<String>,
    /// The repos the plan's `**Repo(s):**` line declares, bare names, deduped
    /// in first-seen order — pushed as work-unit `metadata.repos` when
    /// non-empty. Parsed by [`super::body_push::extract_repos`], the ONE
    /// parser of that line (it also feeds the plan-library `repos` facet).
    pub repos: Vec<String>,
    /// Provenance back-link: the source file path the caller supplied.
    pub source_path: String,
    /// Raw body, retained like coord's `ParsedPlan.content`.
    pub content: String,
}

/// Derive the plan slug from a file path: strip directory and a trailing
/// `.md` extension. Mirrors coord's filename->slug derivation.
pub fn slug_from_filename(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or(&normalized);
    base.strip_suffix(".md").unwrap_or(base).to_string()
}

/// `YYYY-MM-DD` from a date-prefixed stem, as an RFC-3339 UTC midnight.
///
/// The one place a plan's authoring date is derived, for BOTH sinks: the
/// plan-library artifact's `authored_at` (`body_push`) and the coord work-unit
/// upsert's `authored_at` (`push`). Two writers with one derivation converge on
/// one answer under coord's COALESCE; a second derivation is how they drift.
/// The shape is anchored — four digits, `-`, two, `-`, two, `-` — so
/// `feature-2026-01-01-x` is NOT dated, and Phase A's SQL backfill mirrors it
/// (`slug ~ '^\d{4}-\d{2}-\d{2}-'`).
///
/// Returns `None` for an undated stem (the three root `prompts/` files, and
/// any plan named without a date) rather than inventing a date — absent is
/// UNKNOWN, which each sink renders honestly; a fabricated one would not be.
///
/// The shape check alone is not enough: `2026-02-30-bogus` has the shape and
/// is not a date. coord deserializes the field as `Option<DateTime<Utc>>`, so
/// an impossible date would reject the WHOLE upsert — title, status and
/// metadata included — not just the date. The calendar check
/// (`NaiveDate::from_ymd_opt`) turns such a stem into `None`, which the wire
/// omits, so the rest of the upsert still lands.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
pub fn authored_at_from_stem(stem: &str) -> Option<String> {
    let b = stem.as_bytes();
    if b.len() < 11 {
        return None;
    }
    let digit = |i: usize| b[i].is_ascii_digit();
    if !(digit(0) && digit(1) && digit(2) && digit(3)) || b[4] != b'-' {
        return None;
    }
    if !(digit(5) && digit(6)) || b[7] != b'-' {
        return None;
    }
    if !(digit(8) && digit(9)) || b[10] != b'-' {
        return None;
    }
    // Shape verified above, so these parses cannot fail; the calendar can.
    let y: i32 = stem[..4].parse().ok()?;
    let m: u32 = stem[5..7].parse().ok()?;
    let d: u32 = stem[8..10].parse().ok()?;
    chrono::NaiveDate::from_ymd_opt(y, m, d)?;
    Some(format!("{}T00:00:00Z", &stem[..10]))
}

/// Match the longest convention status phrase at the start of `s`
/// (case-insensitive, word-boundary terminated so `drafty` does NOT match
/// `draft`). Returns the underscore-normalized canonical status on a match.
/// Ported verbatim from coord's `match_known_status`, with the vocabulary
/// supplied by [`PlanConvention`] instead of a hardcoded constant.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn match_known_status(s: &str, conv: &PlanConvention) -> Option<String> {
    let lower = s.to_lowercase();
    let mut best: Option<&str> = None;
    for phrase in &conv.status_phrases {
        let phrase = phrase.as_str();
        if !lower.starts_with(phrase) {
            continue;
        }
        // Boundary check: the phrase must be the whole remainder or be
        // followed by a non-word character (whitespace, `.`, `,`, ...).
        let boundary_ok = match lower[phrase.len()..].chars().next() {
            None => true,
            Some(c) => !(c.is_alphanumeric() || c == '_'),
        };
        if boundary_ok && best.is_none_or(|b| phrase.len() > b.len()) {
            best = Some(phrase);
        }
    }
    best.map(|p| p.replace(' ', "_"))
}

/// Normalize a raw status token (`IN_PROGRESS`, `In Progress`, `shipped`) to
/// the canonical lowercased + underscore-joined form. Ported from coord's
/// `normalize_status`.
fn normalize_status(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .trim_end_matches([',', '.', ':', '*'])
        .chars()
        .map(|c| if c.is_whitespace() { '_' } else { c })
        .collect();
    cleaned.to_lowercase()
}

/// Parse the remainder of a `> **Status:` stamp into an opaque status string.
/// Uses the convention's phrases for multi-word tokenization, but NEVER rejects
/// an unknown stamp — an unrecognized status flows through verbatim
/// (normalized), unlike coord which gated against its fixed vocabulary.
fn parse_status_value(stamp_remainder: &str, conv: &PlanConvention) -> String {
    // `**Status:** SHIPPED` closes the bold span before the value, not after it.
    let mut s = stamp_remainder
        .trim()
        .trim_start_matches('*')
        .trim_start()
        .to_string();
    // Drop a trailing `**` if the stamp closes the bold span on this line.
    if let Some(stripped) = s.strip_suffix("**") {
        s = stripped.trim().to_string();
    }
    if let Some(known) = match_known_status(&s, conv) {
        return known;
    }
    // Unknown status: keep it (opaque). Take the first whitespace/`.`/`,`
    // terminated token so a trailing date/prose doesn't bleed into the status.
    let token = s
        .split(|c: char| c.is_whitespace() || c == '.' || c == ',')
        .next()
        .unwrap_or("")
        .trim();
    if !token.is_empty() {
        normalize_status(token)
    } else {
        s.split_whitespace()
            .next()
            .map(normalize_status)
            .unwrap_or_default()
    }
}

/// Collect the lines of the first `> **Status:` blockquote (the contiguous run
/// of `>`-prefixed lines starting at the status line). Used for `Depends-On:`
/// extraction, which the canonical rule confines to this block.
fn status_blockquote_lines(body: &str) -> Vec<&str> {
    let mut lines = body.lines();
    // Advance to the first `> **Status:` line.
    let mut collecting = false;
    let mut out: Vec<&str> = Vec::new();
    for line in lines.by_ref() {
        let t = line.trim_start();
        if !collecting {
            if t.starts_with("> **Status:") {
                collecting = true;
                out.push(line);
            }
            continue;
        }
        // Contiguous blockquote: stop at the first non-`>` line.
        if t.starts_with('>') {
            out.push(line);
        } else {
            break;
        }
    }
    out
}

/// True iff `tok` is a date-prefixed plan stem (`YYYY-MM-DD-<kebab>`), the same
/// token shape the canonical `resolve-plan-deps.py` keeps.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn is_plan_stem(tok: &str) -> bool {
    let b = tok.as_bytes();
    if b.len() < 12 {
        return false;
    }
    let digit = |i: usize| b[i].is_ascii_digit();
    if !(digit(0) && digit(1) && digit(2) && digit(3)) || b[4] != b'-' {
        return false;
    }
    if !(digit(5) && digit(6)) || b[7] != b'-' {
        return false;
    }
    if !(digit(8) && digit(9)) || b[10] != b'-' {
        return false;
    }
    let rest = &tok[11..];
    !rest.is_empty()
        && rest
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Extract canonical `Depends-On:` stems from the status blockquote.
///
/// Mirrors `resolve-plan-deps.py`: every case-sensitive `Depends-On:`
/// occurrence contributes the date-prefixed stem tokens on the REMAINDER of
/// that physical line; union deduped, order-preserving.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn extract_depends_on(body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in status_blockquote_lines(body) {
        let mut search_from = 0usize;
        while let Some(rel) = line[search_from..].find("Depends-On:") {
            let abs = search_from + rel;
            let remainder = &line[abs + "Depends-On:".len()..];
            for raw in remainder.split([' ', '\t', ',']) {
                let tok = raw.trim_matches(|c: char| !(c.is_alphanumeric() || c == '-'));
                if is_plan_stem(tok) && !out.iter().any(|e| e == tok) {
                    out.push(tok.to_string());
                }
            }
            search_from = abs + "Depends-On:".len();
        }
    }
    out
}

/// `github.com/<owner>/<repo>/pull/<n>` (host matched case-insensitively,
/// `www.` allowed). The left boundary refuses another host that merely ends the
/// same way (`notgithub.com`, `gist.github.com`). The trailing `\b` refuses a
/// number glued to a word character (`/pull/706abc` is not PR 706); a following
/// `/`, `#`, `)` or `.` is fine (`/pull/706/files`, `/pull/706#discussion_r1`).
static PR_URL: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?:^|[^A-Za-z0-9.-])(?i:(?:www\.)?github\.com)/([A-Za-z0-9._-]+)/([A-Za-z0-9._-]+)/pull/([0-9]+)\b",
    )
    .expect("valid regex")
});

/// `<repo>#<n>` where `<repo>` is `[A-Za-z0-9._-]+` that starts and ends with an
/// alphanumeric, optionally `owner/` first (`[A-Za-z0-9-]+`, GitHub's own owner
/// grammar, so a host like `example.com/page#12` is not an owner).
///
/// The `regex` crate has no look-behind, so the left boundary is a consumed
/// group: start of line, or one character that cannot continue a path. `/` is
/// deliberately NOT a boundary, so a URL's path tail (`https://host/page#12`)
/// or a file path (`plans/x.md#phase-2`) does not start a ref mid-path; `#` is
/// not one either, so `a#b#3` is not read as `b#3`; nor are `?` and `&`, so a
/// URL's bare query (`?foo#12`) is not read as `foo#12`. `=` stays a boundary
/// because `coord:downstream-of=qontinui/qontinui-web#388` is a real ref, so
/// `?q=foo#12` does still yield one, and coord skips a repo it cannot resolve.
/// The same consumed boundary means the second ref of a joined pair
/// (`coord#787/runner#661`) is not read. The number must be all digits up to a
/// word boundary, so a bare markdown anchor (`#section`) never yields one;
/// [`continues_as_hyphenated_word`] covers `README#2-setup`.
static PR_HASH_REF: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?:^|[^A-Za-z0-9._/#?&-])((?:[A-Za-z0-9-]+/)?[A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?)#([0-9]+)\b",
    )
    .expect("valid regex")
});

/// A number followed by `-<word>` (`README#2-setup`) is a heading anchor, not a
/// PR. `\b` accepts the hyphen, and the `regex` crate has no look-ahead; consuming
/// the next character in [`PR_HASH_REF`] would eat the left boundary of an
/// adjacent ref, so this is checked on the text after the match instead.
fn continues_as_hyphenated_word(after: &str) -> bool {
    let mut chars = after.chars();
    chars.next() == Some('-') && chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
}

/// A `<repo>#<n>` whose repo is a markdown file (`notes.md#2`) is a heading
/// anchor that happens to be numeric, not a PR.
fn is_markdown_path(repo: &str) -> bool {
    let lower = repo.to_ascii_lowercase();
    lower.ends_with(".md") || lower.ends_with(".markdown")
}

/// Extract PR references from the status blockquote — the same block, and the
/// same confinement, as [`extract_depends_on`]. A body-wide scan would read
/// every PR a plan's prose merely DISCUSSES (prior art, incidents, the PR that
/// introduced a bug) as a delivery claim.
///
/// Exactly three spellings count, and no others:
///
/// * `github.com/<owner>/<repo>/pull/<n>` → repo `owner/repo`;
/// * `<repo>#<n>` → repo kept as written;
/// * `<owner>/<repo>#<n>` → repo kept as written. The plan names only the first
///   two, but about 900 status-block refs in the plan corpus use this one, and
///   dropping them would lose exactly the unambiguous refs.
///
/// A spaced `<repo> #<n>` is not a ref: the plan excludes it.
///
/// A bare `#<n>` names no repo and is not a ref. A commit SHA is never a ref.
/// `<n>` must be a positive integer that fits a `u32`; anything else is
/// dropped. Deduped on `(repo, pr_number)`, in document order (line, then
/// column). Pure: logs nothing.
pub fn extract_pr_refs(body: &str) -> Vec<PrRef> {
    let mut out: Vec<PrRef> = Vec::new();
    for line in status_blockquote_lines(body) {
        let mut found: Vec<(usize, PrRef)> = Vec::new();
        for c in PR_URL.captures_iter(line) {
            let (Some(whole), Some(owner), Some(repo), Some(n)) =
                (c.get(0), c.get(1), c.get(2), c.get(3))
            else {
                continue;
            };
            if let Some(pr_number) = positive_u32(n.as_str()) {
                found.push((
                    whole.start(),
                    PrRef {
                        repo: format!("{}/{}", owner.as_str(), repo.as_str()),
                        pr_number,
                    },
                ));
            }
        }
        for c in PR_HASH_REF.captures_iter(line) {
            let (Some(repo), Some(n)) = (c.get(1), c.get(2)) else {
                continue;
            };
            if is_markdown_path(repo.as_str())
                || line
                    .get(n.end()..)
                    .is_some_and(continues_as_hyphenated_word)
            {
                continue;
            }
            if let Some(pr_number) = positive_u32(n.as_str()) {
                found.push((
                    repo.start(),
                    PrRef {
                        repo: repo.as_str().to_string(),
                        pr_number,
                    },
                ));
            }
        }
        found.sort_by_key(|(pos, _)| *pos);
        for (_, r) in found {
            if !out.contains(&r) {
                out.push(r);
            }
        }
    }
    out
}

/// `s` (all ASCII digits by construction) as a PR number: `> 0` and fits `u32`.
fn positive_u32(s: &str) -> Option<u32> {
    s.parse::<u32>().ok().filter(|n| *n > 0)
}

/// coord's own area grammar, `[a-z0-9]+(-[a-z0-9]+)*`: non-empty, lowercase
/// ASCII letters and digits in segments joined by single hyphens.
///
/// A byte-for-byte mirror of `is_kebab_case` in `qontinui-coord`
/// `crates/coord/src/work_unit_registry.rs`, which is what coord's
/// `area=` filter and its `metadata_area_warnings` judge a stored area by. A
/// looser local predicate (`^[a-z0-9][a-z0-9-]*$`) would admit `a--b` and
/// `a-`, which coord would then warn on and no canonical filter would match.
pub(crate) fn is_kebab_case(s: &str) -> bool {
    !s.is_empty()
        && s.split('-').all(|seg| {
            !seg.is_empty()
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// Why a status-block kebab header declaration (`Area:`, `Initiative-Item:`)
/// was not accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderRejection {
    /// A recognised key whose value fails [`is_kebab_case`] — kept verbatim.
    NotKebab(String),
    /// A recognised near-miss spelling of the key (`**Area**:`, `*Area:*`).
    /// Its value is NOT read: the spelling itself is the defect to fix.
    Misspelled(&'static str),
}

/// One kebab-valued status-block header key, spelled every way the scanner
/// recognises it. `Area:` and `Initiative-Item:` share one scanner
/// ([`key_on_line`]) so their key and value rules cannot drift apart.
#[derive(Debug)]
struct KebabHeader {
    /// The bolded key's opener, `**Area:` — matched anywhere on a line.
    bold: &'static str,
    /// The unbolded key, `Area:` — matched only as the first token after `>`.
    plain: &'static str,
    /// Near-miss `**Area**:` — rejected with the spelling named.
    bold_outside_colon: &'static str,
    /// Near-miss `*Area:*` — rejected with the spelling named.
    italic: &'static str,
}

/// `Area:` — work-unit `metadata.area`.
const AREA_HEADER: KebabHeader = KebabHeader {
    bold: "**Area:",
    plain: "Area:",
    bold_outside_colon: "**Area**:",
    italic: "*Area:*",
};

/// `Initiative-Item:` — work-unit `metadata.initiative_item` (plan
/// `2026-09-20-what-is-the-state-of-my-projects-and-what-needs-me-is-answerable-from-one-screen`,
/// Phase 5). Modelled line-for-line on [`AREA_HEADER`].
const INITIATIVE_ITEM_HEADER: KebabHeader = KebabHeader {
    bold: "**Initiative-Item:",
    plain: "Initiative-Item:",
    bold_outside_colon: "**Initiative-Item**:",
    italic: "*Initiative-Item:*",
};

impl std::fmt::Display for HeaderRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotKebab(v) => {
                write!(f, "value {v:?} is not kebab-case ([a-z0-9]+(-[a-z0-9]+)*)")
            }
            Self::Misspelled(k) => {
                // The key's own name, recovered from the near-miss spelling:
                // `**Area**:` and `*Area:*` both name `Area`.
                let name = k.trim_matches(['*', ':']);
                write!(f, "key spelled {k:?}; write `**{name}:**` (value not read)")
            }
        }
    }
}

/// What the status blockquote declares for one kebab header (the plan's area,
/// or its initiative item).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderDecl {
    /// No such key in the status blockquote (including a plan whose only
    /// `Area:` / `Initiative-Item:` line sits outside it, e.g. in a second
    /// blockquote after a blank line). Not a defect — nothing is warned.
    Absent,
    /// A key whose value satisfies [`is_kebab_case`].
    Accepted(String),
    /// A key that was found but not accepted — see [`HeaderRejection`].
    Rejected(HeaderRejection),
}

impl HeaderDecl {
    /// Split into the `(accepted value, rejection)` pair [`ParsedWorkUnit`]
    /// carries; `Absent` is `(None, None)` — nothing to push, nothing to warn.
    fn into_parts(self) -> (Option<String>, Option<HeaderRejection>) {
        match self {
            Self::Absent => (None, None),
            Self::Accepted(v) => (Some(v), None),
            Self::Rejected(why) => (None, Some(why)),
        }
    }
}

/// A key match on one line: its byte offset and what it resolves to.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn key_on_line(line: &str, key: &KebabHeader) -> Option<(usize, HeaderDecl)> {
    let mut best: Option<(usize, HeaderDecl)> = None;
    let mut consider = |pos: usize, decl: HeaderDecl| {
        if best.as_ref().is_none_or(|(b, _)| pos < *b) {
            best = Some((pos, decl));
        }
    };

    // (a) The bolded key, anywhere on the line: e.g. `**Area:**` (and the
    //     Status-style `**Area: x**`, whose closer follows the value).
    if let Some(pos) = line.find(key.bold) {
        consider(pos, header_value(&line[pos + key.bold.len()..]));
    }
    // (b) The unbolded key, ONLY as the first token after `>`: prose such as
    //     "covers the grey Area: see below" never counts (same for any key).
    let lead = line.len() - line.trim_start().len();
    let after_gt = line
        .trim_start()
        .strip_prefix('>')
        .unwrap_or(line.trim_start());
    let content = after_gt.trim_start();
    if let Some(rest) = content.strip_prefix(key.plain) {
        consider(lead, header_value(rest));
    }
    // (c) Recognised near-misses: rejected with the spelling named, so a
    //     declaration never vanishes silently.
    if let Some(pos) = line.find(key.bold_outside_colon) {
        consider(
            pos,
            HeaderDecl::Rejected(HeaderRejection::Misspelled(key.bold_outside_colon)),
        );
    }
    let mut from = 0;
    while let Some(rel) = line[from..].find(key.italic) {
        let pos = from + rel;
        from = pos + 1;
        // Part of the bolded key (e.g. `**Area:**`), which (a) already handles.
        if line[..pos].ends_with('*') {
            continue;
        }
        consider(
            pos,
            HeaderDecl::Rejected(HeaderRejection::Misspelled(key.italic)),
        );
        break;
    }
    best
}

/// Read the value that follows a key (see [`extract_area`] for the rule).
fn header_value(after_key: &str) -> HeaderDecl {
    let rest = after_key
        .strip_prefix("**")
        .unwrap_or(after_key)
        .trim_start();
    // A bolded VALUE (`**Area:** **x**`): its opener goes, symmetrically with
    // the trailing `*` trim below.
    let rest = rest.strip_prefix("**").unwrap_or(rest);
    let value = match rest.strip_prefix('`') {
        Some(code) => code.split('`').next().unwrap_or(code),
        None => rest
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_end_matches(['.', ',', ';', ':', ')', '*']),
    };
    if is_kebab_case(value) {
        HeaderDecl::Accepted(value.to_string())
    } else {
        HeaderDecl::Rejected(HeaderRejection::NotKebab(value.to_string()))
    }
}

/// Extract the plan's `Area:` from the status blockquote — the same block (the
/// first `> **Status:` blockquote, up to its first non-`>` line), and the same
/// case-sensitive key convention, as [`extract_depends_on`]. A body-wide scan
/// would pick up quoted `Area:` examples in plan prose.
///
/// **The key.** Two spellings count:
///
/// * the bolded `**Area:**` (or `**Area: x**`) ANYWHERE on a status-block
///   line — `**Repo:** … **Area:** x` and `` `repo`.**Area:** x `` included;
/// * the unbolded `Area:` ONLY as the first token after `>` and whitespace
///   (`> Area: x`). Mid-line prose — "covers the grey Area: see below" — and
///   inline code (`` `Area:` ``) are never keys.
///
/// Two recognised near-misses, `**Area**:` and `*Area:*`, are
/// [`HeaderDecl::Rejected`] with [`HeaderRejection::Misspelled`] and their value
/// is not read. The FIRST key in the block (earliest line, then earliest
/// position) decides; a later one is never consulted, so a malformed
/// declaration is reported rather than silently shadowed.
///
/// **The value.** After the key, one optional `**` (the bold closer), any
/// whitespace, and one optional `**` (a bolded value's opener) are skipped.
/// Then:
///
/// * if the next character is a backtick, the value is everything up to the
///   next backtick (`` `published-parity` (work-unit …) `` → `published-parity`;
///   an unclosed backtick takes the rest of the line, which then fails the
///   grammar);
/// * otherwise it is the first whitespace-delimited token with trailing
///   `.`, `,`, `;`, `:`, `)` and `*` removed (`Area: domain-cost-ledger.` →
///   `domain-cost-ledger`, `**Area:** **x**` → `x`).
///
/// Nothing else is normalised — no lowercasing, no `_`→`-`. The value is then
/// judged by [`is_kebab_case`]: `` `agent_worktree` reclaim `` is rejected as
/// `agent_worktree`, never guessed into shape.
///
/// Pure: this function and [`parse_work_unit`] log nothing. Every loop that
/// pushes work units warns about a rejection (`trigger::warn_if_header_rejected`).
pub fn extract_area(body: &str) -> HeaderDecl {
    extract_kebab_header(body, &AREA_HEADER)
}

/// Extract the plan's `Initiative-Item:` from the status blockquote — the key
/// of the initiative `in_scope` entry the plan serves. The scanner only stores
/// it, as `metadata.initiative_item`. Counting a unit under its key (and a
/// unit without one as `unattributed`, never guessed) is the job of coord's
/// project-state reader (`crates/coord/src/project_state.rs`, qontinui-coord
/// `5e86b939d`), which reads `metadata ->> 'initiative_item'`. Every rule is
/// [`extract_area`]'s, applied to
/// the key `Initiative-Item:`: the same block, the same two accepted key
/// spellings, the same two rejected near-misses, the same value delimiting and
/// the same [`is_kebab_case`] grammar, because the scanner is shared.
pub fn extract_initiative_item(body: &str) -> HeaderDecl {
    extract_kebab_header(body, &INITIATIVE_ITEM_HEADER)
}

/// The shared body of [`extract_area`] and [`extract_initiative_item`]: the
/// FIRST `key` in the status blockquote decides.
fn extract_kebab_header(body: &str, key: &KebabHeader) -> HeaderDecl {
    for line in status_blockquote_lines(body) {
        if let Some((_, decl)) = key_on_line(line, key) {
            return decl;
        }
    }
    HeaderDecl::Absent
}

/// A heading that opens a **phase-list section** (arms B and C of
/// [`detect_phases`]), tested after one leading enumerator
/// ([`HEADING_ENUMERATOR`]) is stripped: `Phases` / `Phasing`, optionally
/// after ONE qualifier from a closed list — `## 4. Phases`,
/// `## Proposed phases`, `## Rollout / phasing`.
///
/// A closed qualifier list, not "any first word": an open one admitted
/// `### Not phases`, `## Deferred phases` and `## Why Phases 6 and 7 have not
/// landed` from the real corpus, each of which would turn a list of
/// explicitly-NOT-phases into declarations.
static PHASE_LIST_HEADING: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)^(?:(?:proposed|implementation|implementing|execution|delivery|rollout|revised|planned|remaining|the)\s*(?:/|&|and)?\s*)?phas(?:es|ing)\b",
    )
    .expect("valid regex")
});

/// Refusal half of [`PHASE_LIST_HEADING`] (the `regex` crate has no
/// look-ahead): the same prefix followed by `4–5 …`, `A-B …` or `A and B …`,
/// i.e. a heading naming SPECIFIC phases (`Phases 4–5 remain DEFERRED`).
/// Case-sensitive on the capital, so `Phases and risks` still opens a list.
static PHASE_LIST_HEADING_NAMES_PHASES: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"^(?i:(?:proposed|implementation|implementing|execution|delivery|rollout|revised|planned|remaining|the)\s*(?:/|&|and)?\s*)?(?i:phas(?:es|ing))\s+(?:\d|[A-Z](?:[-–]|\s+and\b))",
    )
    .expect("valid regex")
});

/// Text in a phase-list section's introduction that says its list is not
/// this plan's phases (`Under Option B, Phases 1–4 do not exist`).
static NOT_A_PHASE_LIST: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\bdo(?:es)? not exist\b|\bsuperseded\b").expect("valid regex"));

/// One leading section enumerator on a heading: `4.`, `6.1`, `4)`, `§3`, `a.`.
static HEADING_ENUMERATOR: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)^(?:§?\d+(?:\.\d+)*[.)]?|[a-z][.)])\s+").expect("valid regex"));

/// A phase TITLE — `Phase N` (optionally lettered, `2b`) followed by nothing,
/// a dash, a colon, an opening parenthesis or a sentence-ending period — as
/// opposed to a sentence ABOUT a phase (`Phase 3's check could …`, `Phase 0 is
/// a gate`, `Phase 0.3 — …`). Arm B declares only titles; a bold title line
/// ends a phase list (its numbered items are that phase's STEPS); and a title
/// outranks a sentence when both name the same index.
static PHASE_TITLE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^Phase\s+(\d+)([a-z]?)(?:\s*$|\s*[—–:(\-]|\.\s|\.$)").expect("valid regex")
});

/// [`PHASE_TITLE`]'s twin for a LETTERED phase (`Phase A —`, `Phase C1:`):
/// the same title tail after a [`phase_label_at`] label. Used only to RANK an
/// arm-A label's name ([`heading_rank`]); arm B keeps the numeric
/// [`PHASE_TITLE`] alone, so no list item ever declares a label.
static LABEL_PHASE_TITLE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^Phase\s+[A-Z][0-9]*(?:\s*$|\s*[—–:(\-]|\.\s|\.$)").expect("valid regex")
});

/// `Phase` then a LETTERED number (`Phase 1e`, `Phase 2b`).
static LETTERED_PHASE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^Phase\s+\d+[A-Za-z]").expect("valid regex"));

/// A phase title whose name is struck after its prefix:
/// `**Phase 1 — ~~make machine.json …~~ ALREADY EXECUTED**`.
static STRUCK_PHASE_TITLE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^Phase\s+\d+[a-z]?\s*[—–:\-]\s*~~").expect("valid regex"));

/// A list item or table row the plan itself marks as not delivered BY THIS
/// PLAN. Arms B-D are inferred from lists and tables, which routinely carry
/// such rows (`DELEGATED to their own plans`, `Not built`, `NOT NEEDED`,
/// `(optional, later)`); declaring one would leave coord a phase that can
/// never be covered. Arm A — an explicit `Phase N` heading — is NOT filtered:
/// that is the author naming a phase, and whether it was deferred is its
/// delivery state, not whether it exists (filtering headings too removes
/// currently-declared phases, because these words also occur in ordinary
/// phase titles; the census in the plan named on [`detect_phases`] measured it).
static NOT_DELIVERED_MARKER: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)not scheduled|not this plan|not built|not needed|\(defer|\bdeferred\b|\bdelegated\b|\bdropped\b|\bwithdrawn\b|\bsplit (?:out|to|into)\b|follow-?up plan|separate plan|\bits own plan\b|\bown plan, own vet\b|\bdischarged\b|\bmoot\b|\(optional\b|\bstretch\b|\bskip if\b|\bseparately\b|\(separate\)|\balready exists?\b",
    )
    .expect("valid regex")
});

/// A phase-table data row's first cell: `1`, `**2**`, `2b`, `Phase 3`, `P4`,
/// `1a — base theory doc`, `3 (coord)`. After the number only the end of the
/// cell or a title separator may follow, so `1.5`, `3(a)` and `33 of 52 rustc
/// units` do not declare their leading integer; ranges are refused separately
/// ([`PHASE_TABLE_RANGE`]).
static PHASE_TABLE_CELL: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)^\**(?:Phase\s+|P)?(\d+)([a-z]?)\**(?:$|\s*[—:]|\s+[–-]\s|\s+\()")
        .expect("valid regex")
});

/// A range in a phase-table cell — `4 – 6`, `4—6`, `Phase 4 - 6` — names
/// several phases at once and is not a declaration of its first.
static PHASE_TABLE_RANGE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)^\**(?:Phase\s+|P)?\d+\s*[–—-]\s*\d").expect("valid regex"));

/// A table's separator-row cell: `---`, `:---`, `---:`, `:-:`.
static TABLE_SEPARATOR_CELL: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^:?-+:?$").expect("valid regex"));

/// A fence line: three or more backticks or tildes, then an info string. A
/// backtick fence's info string may not contain a backtick (CommonMark), so
/// ```` ```x` ```` is inline code, not a fence.
fn fence_line(t: &str) -> Option<(char, usize, bool)> {
    static FENCE_LINE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"^(`{3,}|~{3,})(.*)$").expect("valid regex"));
    let caps = FENCE_LINE.captures(t)?;
    let ch = caps[1].chars().next()?;
    if ch == '`' && caps[2].contains('`') {
        return None;
    }
    Some((ch, caps[1].len(), caps[2].trim().is_empty()))
}

/// `rest` begins with `Phase`, a whitespace boundary, then digits — the token
/// shape arm A has always keyed on. Returns the index.
fn phase_index_at(rest: &str) -> Option<u32> {
    let after = rest.strip_prefix("Phase")?;
    if !after.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let digits: String = after
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// What an arm-A line's `Phase <token>` declares: a number or a label.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PhaseKey {
    /// `Phase 3`, `Phase 2b` — [`phase_index_at`], unchanged.
    Index(u32),
    /// `Phase A`, `Phase C1` — [`phase_label_at`].
    Label(String),
}

/// The arm-A phase-key reader: the numeric reading first (so `Phase 2b` and
/// `Phase 1B` keep declaring their integer, exactly as before), else a label.
fn phase_key_at(rest: &str) -> Option<PhaseKey> {
    match phase_index_at(rest) {
        Some(index) => Some(PhaseKey::Index(index)),
        None => phase_label_at(rest).map(PhaseKey::Label),
    }
}

/// `rest` begins with `Phase`, a whitespace boundary, then a LABEL — one
/// capital ASCII letter and optional ASCII digits (`A`, `C1`, `R2`) — followed
/// by the end of the text or a character outside `[A-Za-z0-9_]` (plan
/// `2026-11-09-lettered-phase-headings-never-reach-coords-phase-declaration`, D1).
///
/// A label followed by `.` and a digit is a dotted cross-reference to another
/// plan's sub-phase (`Phase D.3`) and is not a label. `Phase AB`, `Phase Two`
/// and `Phase A_x` are not labels either (the boundary rule); `Phase ordering`
/// is not (lower case).
fn phase_label_at(rest: &str) -> Option<String> {
    let after = rest.strip_prefix("Phase")?;
    if !after.starts_with(char::is_whitespace) {
        return None;
    }
    let mut chars = after.trim_start().chars();
    let first = chars.next().filter(char::is_ascii_uppercase)?;
    let digits: String = chars.clone().take_while(char::is_ascii_digit).collect();
    // The digits are ASCII, so their char count is their length.
    let mut tail = chars.skip(digits.len());
    match tail.next() {
        None => {}
        Some(c) if c.is_ascii_alphanumeric() || c == '_' => return None,
        Some('.') if tail.next().is_some_and(|c| c.is_ascii_digit()) => return None,
        Some(_) => {}
    }
    Some(format!("{first}{digits}"))
}

/// A label-shaped token: one capital ASCII letter, then only ASCII digits.
fn is_label_token(token: &str) -> bool {
    let mut chars = token.chars();
    chars.next().is_some_and(|c| c.is_ascii_uppercase()) && chars.all(|c| c.is_ascii_digit())
}

/// D3's undeclared-title detector, for an arm-A line's text (a heading's text
/// after its enumerator, or a bold line's span).
///
/// The token is the maximal `[A-Za-z0-9]+` run after `Phase` and whitespace.
/// It is reported when it starts with a capital, is not label-shaped
/// ([`is_label_token`] — a label, or a `Phase D.3` cross-reference, is never
/// reported), and is followed by a TITLE TAIL: the end of the text, `—`, `–`,
/// `:`, `(` or `-` (each after optional whitespace), or a `.` that ends the
/// text or precedes whitespace. So `Phase Two —`, `Phase II:` and `Phase AB`
/// are reported; `Phase ordering` (lower case, a section word) and
/// `Phase Two is next` (a sentence) are not.
fn undeclared_phase_token(text: &str) -> Option<String> {
    let after = text.strip_prefix("Phase")?;
    if !after.starts_with(char::is_whitespace) {
        return None;
    }
    let from = after.trim_start();
    let token: String = from
        .chars()
        .take_while(char::is_ascii_alphanumeric)
        .collect();
    if !token.starts_with(|c: char| c.is_ascii_uppercase()) || is_label_token(&token) {
        return None;
    }
    // The token is ASCII, so its byte length is a char boundary.
    let tail = from.get(token.len()..)?;
    let spaced = tail.trim_start();
    let title_tail = spaced.is_empty()
        || spaced.starts_with(['—', '–', ':', '(', '-'])
        || tail
            .strip_prefix('.')
            .is_some_and(|r| r.is_empty() || r.starts_with(char::is_whitespace));
    title_tail.then_some(token)
}

/// Record an undeclared token, deduped, up to [`PHASES_UNDECLARED_CAP`].
fn record_undeclared(out: &mut Vec<String>, token: String) {
    if out.len() < PHASES_UNDECLARED_CAP && !out.contains(&token) {
        out.push(token);
    }
}

/// The content of a bold span, given the text just AFTER its opening `**`:
/// everything up to the closing `**`, or the whole remainder when the span
/// does not close on this line.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn bold_span(s: &str) -> String {
    match s.find("**") {
        Some(i) => s[..i].trim().to_string(),
        None => s.trim_end_matches(['*']).trim().to_string(),
    }
}

/// `rest` (the text after a line's opening `**`) is a BARE bold phase
/// mention — `Phase N` or `Phase Nx` (ASCII digits, either letter case: the
/// shapes [`phase_index_at`] and [`LETTERED_PHASE`] accept), nothing else
/// inside the span — that
/// the same line continues as sentence prose: right after the closing `**`
/// comes `,` `.` `;`, or (after whitespace) a lowercase word.
///
/// Coord finding f4812a7f: the wrapped paragraph line
/// `**Phase 6**, near-verbatim. **Resolved …** (see "Vet` cited ANOTHER
/// plan's Phase 6 and was declared as this plan's phase 6, so the unit's
/// phases read [1,2,6,3] and `phases_remaining` stayed [6] forever. A bare
/// span used as a noun phrase is the shape of a citation; a title either
/// ends the line (`**Phase 2**`), names itself through a separator, a
/// parenthetical or a capitalised word (`**Phase 2** — x`, `**Phase 2**
/// (small)`), or carries its name inside the span (`**Phase 1 — parser.**
/// body`, `**Phase 2:** description` — both still declare). The rule is
/// deliberately this narrow: a non-bare span is left to [`heading_rank`],
/// whose sentence/title split already exists, and every other arm is
/// untouched.
fn bold_phase_opens_a_sentence(rest: &str) -> bool {
    static BARE_PHASE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"^Phase\s+[0-9]+[A-Za-z]?$").expect("valid regex"));
    let Some((span, after)) = rest.split_once("**") else {
        return false;
    };
    if !BARE_PHASE.is_match(span.trim()) {
        return false;
    }
    bold_span_continues_as_a_sentence(after)
}

/// A bare bold LABEL span (`**Phase A**, near-verbatim.`, `**Phase C1** of
/// the other plan`) continued as sentence prose: the citation shape of
/// [`bold_phase_opens_a_sentence`], so it declares no label (plan
/// `2026-11-09-lettered-phase-headings-never-reach-coords-phase-declaration`,
/// Phase 2). Unlike the numeric case it is NOT made inert: before labels
/// existed such a line was an ordinary column-0 bold line that ended the
/// phase list, and it still does, so numeric output is unchanged.
fn bold_phase_label_opens_a_sentence(rest: &str) -> bool {
    static BARE_LABEL: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"^Phase\s+[A-Z][0-9]*$").expect("valid regex"));
    rest.split_once("**").is_some_and(|(span, after)| {
        BARE_LABEL.is_match(span.trim()) && bold_span_continues_as_a_sentence(after)
    })
}

/// The text after a bare bold span's closing `**` continues the line as
/// sentence prose: `,` `.` `;` right after it, or (after whitespace) a
/// lowercase word.
fn bold_span_continues_as_a_sentence(after: &str) -> bool {
    if after.starts_with([',', '.', ';']) {
        return true;
    }
    let word = after.trim_start();
    after.len() != word.len() && word.starts_with(|c: char| c.is_lowercase())
}

/// A list item's ordinal and content: `- x` / `* x` / `+ x` → `(None, "x")`,
/// `3. x` / `3) x` → `(Some(3), "x")`; `None` for a line that is not a list
/// item. `t` is already trimmed. The marker must be followed by whitespace, so
/// `-x` and `1.5 x` are not items.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn list_item(t: &str) -> Option<(Option<u32>, &str)> {
    let marker_end = if t.starts_with(['-', '*', '+']) {
        1
    } else {
        let digits_end = t.find(|c: char| !c.is_ascii_digit())?;
        if digits_end == 0 || !t[digits_end..].starts_with(['.', ')']) {
            return None;
        }
        digits_end + 1
    };
    let rest = &t[marker_end..];
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let ordinal = if marker_end == 1 {
        None
    } else {
        Some(t[..marker_end - 1].parse().ok()?)
    };
    Some((ordinal, rest.trim_start()))
}

/// Content that opens struck through — `~~x~~` or `**~~x~~**` — was dropped.
fn is_struck(content: &str) -> bool {
    content.trim_start_matches('*').starts_with("~~")
}

/// Which lines sit inside a fenced code block. A fence closes only on the SAME
/// character, at least as long, with no info string. A fence still open at the
/// end of the document is treated as NOT a fence: the only way a plan ends
/// inside one is a mis-nested fence, and reading the rest of the plan as code
/// would silently drop every phase after it (measured: one corpus plan lost its
/// `## Phase 3` that way).
fn fenced_lines(lines: &[&str]) -> Vec<bool> {
    let mut mask = vec![false; lines.len()];
    let mut open: Option<(char, usize, usize)> = None;
    for (n, line) in lines.iter().enumerate() {
        let fence = fence_line(line.trim());
        match (open, fence) {
            (None, Some((ch, len, _))) => {
                open = Some((ch, len, n));
                mask[n] = true;
            }
            (Some((ch, len, _)), fence) => {
                mask[n] = true;
                if fence.is_some_and(|(c, l, bare)| c == ch && l >= len && bare) {
                    open = None;
                }
            }
            (None, None) => {}
        }
    }
    if let Some((_, _, from)) = open {
        mask[from..].iter_mut().for_each(|m| *m = false);
    }
    mask
}

/// Where the scan stands relative to a phase list (arms B and C).
#[derive(Clone, Copy, PartialEq, Eq)]
enum PhaseList {
    /// Not in a phase-list section, or its list has ended.
    Off,
    /// In a phase-list section's direct body, before its first item.
    Armed,
    /// Inside the section's first column-0 list. `procedure` is set when the
    /// paragraph introducing the list ends in `:` and never mentions a phase
    /// (`For each allowlisted object:`) — its numbering is a procedure's steps,
    /// so only explicit `**Phase N — …**` titles declare from it.
    InList { procedure: bool },
}

/// Where the scan stands relative to a Markdown table.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TableState {
    /// Not inside a table.
    Outside,
    /// Inside a table whose header's first cell is `Phase`; `name_col` is the
    /// column a row's name falls back to (column 2 when column 1 is a status).
    PhaseTable { name_col: usize },
    /// Inside any other table — its rows are ignored.
    OtherTable,
}

/// How authoritative a declared phase's NAME is; a higher rank renames a
/// lower. Separate from whether arm A declared the index at all
/// ([`Declared::by_heading`]), which is what protects an index from refusal.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum NameRank {
    /// Arm A, a heading or bold line that is a sentence about the phase
    /// (`Phase 4 execution record`, `Phase 1 replay — measured`): a report
    /// ABOUT the phase, the weakest name.
    HeadingSentence,
    /// Arms B-D: a list item or table row outside a phase-list section.
    Inferred,
    /// Arms B-D inside a phase-list section.
    InferredInSection,
    /// Arm A, a heading or bold line that is a phase TITLE.
    HeadingTitle,
}

impl NameRank {
    fn is_heading(self) -> bool {
        matches!(self, NameRank::HeadingSentence | NameRank::HeadingTitle)
    }
}

/// One declared phase, the rank of the name it carries, and whether any arm-A
/// heading declared it.
struct Declared {
    phase: ParsedPhase,
    rank: NameRank,
    by_heading: bool,
}

/// Record `index`, keeping the FIRST occurrence's position; a later occurrence
/// of a higher [`NameRank`] replaces the name, so a status table at the top of
/// a plan cannot rename its `### Phase N — x`, `Phase 4 — tests` wins over an
/// earlier `Phase 4 gap, verified`, and a phase list's own titles win over a
/// later report heading about the same phase.
fn declare(out: &mut Vec<Declared>, index: u32, name: String, rank: NameRank) {
    match out.iter_mut().find(|d| d.phase.index == index) {
        Some(d) => {
            if rank > d.rank {
                d.phase.name = name;
                d.rank = rank;
            }
            d.by_heading |= rank.is_heading();
        }
        None => out.push(Declared {
            phase: ParsedPhase { index, name },
            rank,
            by_heading: rank.is_heading(),
        }),
    }
}

/// The rank of an arm B-D name: higher inside a phase-list section, so the
/// `## Phases` table outranks one under `## Divergent design for B`.
fn inferred_rank(in_section: bool) -> NameRank {
    if in_section {
        NameRank::InferredInSection
    } else {
        NameRank::Inferred
    }
}

/// One declared LABEL phase and the rank of the name it carries. Labels come
/// from arm A only, so there is no refusal to protect against.
struct DeclaredLabel {
    phase: ParsedLabelPhase,
    rank: NameRank,
}

/// [`declare`] for a label: dedupe by label keeping the FIRST position, and let
/// a later occurrence of a higher [`NameRank`] replace the name (title
/// outranks sentence), exactly as a numeric arm-A entry is ranked.
fn declare_label(out: &mut Vec<DeclaredLabel>, label: String, name: String, rank: NameRank) {
    match out.iter_mut().find(|d| d.phase.label == label) {
        Some(d) => {
            if rank > d.rank {
                d.phase.name = name;
                d.rank = rank;
            }
        }
        None => out.push(DeclaredLabel {
            phase: ParsedLabelPhase { label, name },
            rank,
        }),
    }
}

/// A bare bold span naming an undeclarable token (`**Phase Two**, cited.`)
/// that the line continues as sentence prose: a citation, not a title, so
/// D3 does not report it — the same shape [`bold_phase_opens_a_sentence`]
/// makes inert for numbers and labels.
fn bold_undeclared_mention_opens_a_sentence(rest: &str) -> bool {
    static BARE_TOKEN: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"^Phase\s+[A-Za-z0-9]+$").expect("valid regex"));
    rest.split_once("**").is_some_and(|(span, after)| {
        BARE_TOKEN.is_match(span.trim()) && bold_span_continues_as_a_sentence(after)
    })
}

/// The rank of an arm-A name. A label title (`Phase A — x`) ranks as a title
/// exactly as a numeric one does; a numeric name can never match the label
/// pattern (it needs a capital where the digits are), so numeric ranking is
/// unchanged.
fn heading_rank(name: &str) -> NameRank {
    if PHASE_TITLE.is_match(name) || LABEL_PHASE_TITLE.is_match(name) {
        NameRank::HeadingTitle
    } else {
        NameRank::HeadingSentence
    }
}

/// Detect the phases a plan DECLARES and project each to a [`ParsedPhase`],
/// deduped by index, in the document order of each index's first occurrence.
///
/// Downstream, coord treats every declared index as a phase that must
/// eventually be delivered, so a false positive is worse than a miss; every
/// arm below is shaped by that. Four arms, chosen from a census of how the
/// plan corpus spells its phases and then narrowed by three independent
/// reviews against the same corpus (plan
/// `2026-09-19-runner-detect-phases-misses-plans-that-list-phases-in-a-table-or-prose`):
///
/// - **A** — a `#`-heading (after an optional section enumerator, so
///   `## 5. Phase 0 — x` counts, unless the number is lettered — `### A.
///   Phase 1e` is another plan's sub-phase) or a `**`-bold line: `Phase`,
///   whitespace, digits. The pre-existing arm; its titles name a phase ahead of
///   every other arm ([`NameRank`]). The same positions also declare a
///   LABEL (`Phase A`, `Phase C1` — [`phase_label_at`]) into
///   [`DetectedPhases::labels`], and report an undeclarable phase TITLE
///   (`Phase Two —` — [`undeclared_phase_token`]) into
///   [`DetectedPhases::undeclared`]; both only at arm A (plan
///   `2026-11-09-lettered-phase-headings-never-reach-coords-phase-declaration`,
///   D1 and D3). Arms B-D stay numeric-only.
/// - **B** — inside a phase list (below), a column-0 list item whose bold text
///   is a phase TITLE ([`PHASE_TITLE`]): `- **Phase 1 — schema**`, never
///   `- **Phase 3's check could ossify**`. Outside a phase-list section a
///   bullet like this is a reference to a phase (of this plan or another), so
///   it does not declare.
/// - **C** — inside a phase list, a column-0 ordered item `N.` / `N)`.
/// - **D** — a data row of a table whose header's first cell is `Phase`
///   ([`PHASE_TABLE_CELL`]).
///
/// A **phase list** is the FIRST column-0 list in the direct body of a
/// phase-list section ([`PHASE_LIST_HEADING`]). It ends at the next heading of
/// any level, at a column-0 bold line that is not a `**Phase N` sentence (a
/// bold pseudo-heading such as `**Definition of done**` or `**Phase 1 — x**`,
/// whose numbered items are something else), and at a column-0 paragraph after
/// its first item. A section whose introduction says its phases do not exist,
/// were superseded, or are not delivered by this plan opens no list and its
/// tables declare nothing ([`NOT_A_PHASE_LIST`]); a list introduced by a
/// procedure's `…:` declares only explicit phase titles.
///
/// Never declared: fenced code ([`fenced_lines`]); blockquotes (status
/// narration such as `> **Phase 4 is HELD**`); mid-line prose; a line that
/// opens with a bare bold phase mention continued as sentence prose
/// (`**Phase 6**, near-verbatim.`, `**Phase 2**.` — coord finding f4812a7f),
/// which is inert, leaving the phase-list state as a blank line would (see
/// [`bold_phase_opens_a_sentence`]); and an arm B-D
/// entry struck through or marked as not delivered by this plan
/// ([`NOT_DELIVERED_MARKER`]). Such an entry also REFUSES its exact index: an
/// index refused anywhere is dropped unless an arm-A heading declares it, so a
/// later unrelated table mentioning the same number cannot re-declare it. These
/// are heuristics over free-form Markdown, not a grammar the corpus agreed to.
/// One consequence is an intended miss: a plan that writes its phases ONLY as
/// column-0 bold-mention paragraphs (`**Phase 1** adds the column. **Phase 2**
/// backfills.`) now declares nothing from them;
/// the census in the plan above is the evidence for each one, and a miss is the
/// intended failure mode.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn detect_phases(body: &str) -> DetectedPhases {
    let lines: Vec<&str> = body.lines().collect();
    let fenced = fenced_lines(&lines);
    let mut out: Vec<Declared> = Vec::new();
    let mut labels: Vec<DeclaredLabel> = Vec::new();
    let mut undeclared: Vec<String> = Vec::new();
    let mut refused: Vec<u32> = Vec::new();
    let mut refuse = |index: Option<u32>, lettered: bool| {
        if let (Some(index), false) = (index, lettered) {
            refused.push(index);
        }
    };
    let mut list = PhaseList::Off;
    let mut in_section = false;
    let mut disowned = false;
    let mut intro = String::new();
    let mut table = TableState::Outside;

    for (line, in_fence) in lines.iter().zip(fenced) {
        let t = line.trim();
        if in_fence || !t.starts_with('|') {
            table = TableState::Outside;
        }
        if in_fence {
            continue;
        }
        let column0 = !line.starts_with([' ', '\t']);

        // Arm A, heading form. A real heading (1-6 `#` then whitespace) also
        // decides whether a phase-list section starts here, and has its
        // section enumerator stripped before the `Phase N` test.
        if t.starts_with('#') {
            let rest = t.trim_start_matches('#');
            let level = t.len() - rest.len();
            let (text, enumerated) = if level <= 6 && rest.starts_with(char::is_whitespace) {
                let text = HEADING_ENUMERATOR.replace(rest.trim(), "").into_owned();
                in_section = PHASE_LIST_HEADING.is_match(&text)
                    && !PHASE_LIST_HEADING_NAMES_PHASES.is_match(&text);
                list = if in_section {
                    PhaseList::Armed
                } else {
                    PhaseList::Off
                };
                intro.clear();
                disowned = false;
                let enumerated = text.len() != rest.trim().len();
                (text, enumerated)
            } else {
                (rest.trim_start().to_string(), false)
            };
            let lettered = LETTERED_PHASE.is_match(&text);
            match phase_key_at(&text) {
                Some(PhaseKey::Index(index)) if !(enumerated && lettered) => {
                    let name = text.trim_end_matches(['#', '*']).trim().to_string();
                    let rank = heading_rank(&name);
                    declare(&mut out, index, name, rank);
                }
                // `### A. Phase 1e`: another plan's sub-phase (unchanged).
                Some(PhaseKey::Index(_)) => {}
                Some(PhaseKey::Label(label)) => {
                    let name = text.trim_end_matches(['#', '*']).trim().to_string();
                    let rank = heading_rank(&name);
                    declare_label(&mut labels, label, name, rank);
                }
                None => {
                    let name = text.trim_end_matches(['#', '*']).trim();
                    if let Some(token) = undeclared_phase_token(name) {
                        record_undeclared(&mut undeclared, token);
                    }
                }
            }
            continue;
        }

        // Arm A, bold form. A bold phase TITLE, or any column-0 bold line that
        // is not about a phase, ends the phase list; a bold SENTENCE about a
        // phase (`**Phase 0 is a gate, not a step.**`) does not. A line that
        // only OPENS with a bare bold phase mention inside sentence prose
        // ([`bold_phase_opens_a_sentence`]) is INERT: it declares nothing and
        // leaves the phase-list state exactly as a blank line would. Falling
        // through to the paragraph handling instead would let it become a
        // section's intro (arming the list after it) or disown the section on
        // a word like `deferred`, dropping that section's phase tables.
        if t.strip_prefix("**")
            .is_some_and(bold_phase_opens_a_sentence)
        {
            continue;
        }
        if let Some(rest) = t.strip_prefix("**") {
            match phase_key_at(rest) {
                Some(PhaseKey::Index(index)) => {
                    let name = bold_span(rest);
                    let rank = heading_rank(&name);
                    if rank == NameRank::HeadingTitle {
                        list = PhaseList::Off;
                    }
                    declare(&mut out, index, name, rank);
                }
                // A label is declared wherever a number in the same position
                // would be. Its effect on the phase-list state is exactly the
                // pre-label one (any column-0 bold line that names no number
                // ends the list), so arms B-D declare byte-identically.
                Some(PhaseKey::Label(label)) => {
                    if column0 {
                        list = PhaseList::Off;
                    }
                    if !bold_phase_label_opens_a_sentence(rest) {
                        let name = bold_span(rest);
                        let rank = heading_rank(&name);
                        declare_label(&mut labels, label, name, rank);
                    }
                }
                None => {
                    if !bold_undeclared_mention_opens_a_sentence(rest) {
                        if let Some(token) = undeclared_phase_token(&bold_span(rest)) {
                            record_undeclared(&mut undeclared, token);
                        }
                    }
                    if column0 {
                        list = PhaseList::Off;
                    }
                }
            }
            continue;
        }

        // Arms B and C: column-0 items of a phase list.
        if column0 && !t.is_empty() {
            if let (Some((ordinal, content)), PhaseList::Armed | PhaseList::InList { .. }) =
                (list_item(t), list)
            {
                let procedure = match list {
                    PhaseList::InList { procedure } => procedure,
                    _ => intro.ends_with(':') && !intro.to_lowercase().contains("phase"),
                };
                list = PhaseList::InList { procedure };
                let bold = content.strip_prefix("**").map(bold_span);
                let title = bold.as_deref().and_then(|b| PHASE_TITLE.captures(b));
                let (index, lettered) = match &title {
                    Some(caps) => (caps[1].parse().ok(), !caps[2].is_empty()),
                    None => (ordinal, false),
                };
                let struck_title = bold
                    .as_deref()
                    .is_some_and(|b| STRUCK_PHASE_TITLE.is_match(b));
                if is_struck(content) || struck_title || NOT_DELIVERED_MARKER.is_match(content) {
                    refuse(index, lettered);
                    continue;
                }
                if title.is_some() || !procedure {
                    if let Some(index) = index {
                        let name = bold.unwrap_or_else(|| content.to_string());
                        declare(&mut out, index, name, inferred_rank(in_section));
                    }
                }
                continue;
            }
            if !t.starts_with('|') {
                match list {
                    PhaseList::Armed
                        if NOT_DELIVERED_MARKER.is_match(t) || NOT_A_PHASE_LIST.is_match(t) =>
                    {
                        list = PhaseList::Off;
                        in_section = false;
                        disowned = true;
                    }
                    PhaseList::Armed => intro = t.to_string(),
                    PhaseList::InList { .. } => list = PhaseList::Off,
                    PhaseList::Off => {}
                }
            }
        }

        // Arm D: tables.
        if t.starts_with('|') {
            let cells: Vec<&str> = t.trim_matches('|').split('|').map(str::trim).collect();
            let first = cells.first().copied().unwrap_or("");
            match table {
                TableState::Outside => {
                    let header = |i: usize| {
                        cells
                            .get(i)
                            .map(|c| c.replace('*', "").trim().to_ascii_lowercase())
                            .unwrap_or_default()
                    };
                    table = if header(0) == "phase" {
                        let status = matches!(header(1).as_str(), "status" | "state");
                        TableState::PhaseTable {
                            name_col: if status { 2 } else { 1 },
                        }
                    } else {
                        TableState::OtherTable
                    };
                }
                TableState::PhaseTable { name_col }
                    if !disowned && !TABLE_SEPARATOR_CELL.is_match(first) =>
                {
                    if PHASE_TABLE_RANGE.is_match(first) {
                        continue;
                    }
                    let Some(caps) = PHASE_TABLE_CELL.captures(first) else {
                        continue;
                    };
                    let index: Option<u32> = caps[1].parse().ok();
                    let name_cell = cells.get(name_col).copied().unwrap_or("");
                    if is_struck(first) || is_struck(name_cell) || NOT_DELIVERED_MARKER.is_match(t)
                    {
                        refuse(index, !caps[2].is_empty());
                        continue;
                    }
                    let Some(index) = index else {
                        continue;
                    };
                    let clean = |s: &str| s.replace('*', "").trim().to_string();
                    // A match that consumed ` (` gives the parenthesis back, so
                    // `3 (coord)` is named `coord`, not `coord)`.
                    let matched = caps[0].len() - usize::from(caps[0].ends_with('('));
                    let after = clean(&first[matched..]);
                    let after =
                        after.trim_matches(|c: char| c.is_whitespace() || "—–:-".contains(c));
                    let after = match after.strip_prefix('(').and_then(|a| a.strip_suffix(')')) {
                        Some(inner) if !inner.contains(['(', ')']) => inner.trim(),
                        _ => after,
                    };
                    let name = [after.to_string(), clean(name_cell), clean(first)]
                        .into_iter()
                        .find(|n| !n.is_empty())
                        .unwrap_or_default();
                    declare(&mut out, index, name, inferred_rank(in_section));
                }
                _ => {}
            }
        }
    }
    DetectedPhases {
        phases: out
            .into_iter()
            .filter(|d| d.by_heading || !refused.contains(&d.phase.index))
            .map(|d| d.phase)
            .collect(),
        labels: labels.into_iter().map(|d| d.phase).collect(),
        undeclared,
    }
}

/// Parse a plan markdown body into a [`ParsedWorkUnit`]. Pure — no IO. `slug`
/// and `source_path` are caller-supplied (the slug comes from the filename, not
/// the body — see [`slug_from_filename`]).
///
/// Status defaults to `"draft"` when no `> **Status:` line is present; title
/// defaults to `None` when no `# ` H1 is present (both matching coord).
///
/// A rejected status-block `Area:` yields `area: None` and is carried on
/// `area_rejected`, not logged here: this parse also runs for the plan-library
/// body sync, which must not repeat the warning.
pub fn parse_work_unit(
    slug: &str,
    source_path: &str,
    body: &str,
    conv: &PlanConvention,
) -> ParsedWorkUnit {
    let mut title: Option<String> = None;
    let mut status: Option<String> = None;

    for line in body.lines() {
        let trimmed = line.trim_start();
        // First H1 wins.
        if title.is_none() {
            if let Some(rest) = trimmed.strip_prefix("# ") {
                let t = rest.trim();
                if !t.is_empty() {
                    title = Some(t.to_string());
                }
            }
        }
        // First `> **Status: ...` blockquote wins.
        if status.is_none() {
            if let Some(after_quote) = trimmed.strip_prefix("> ") {
                if let Some(after_bold) = after_quote.strip_prefix("**Status:") {
                    status = Some(parse_status_value(after_bold, conv));
                }
            }
        }
        if title.is_some() && status.is_some() {
            break;
        }
    }

    let (area, area_rejected) = extract_area(body).into_parts();
    let (initiative_item, initiative_item_rejected) = extract_initiative_item(body).into_parts();
    let DetectedPhases {
        phases,
        labels: phase_labels,
        undeclared: phases_undeclared,
    } = detect_phases(body);

    ParsedWorkUnit {
        slug: slug.to_string(),
        title,
        status: status.unwrap_or_else(|| "draft".to_string()),
        depends_on: extract_depends_on(body),
        area,
        area_rejected,
        initiative_item,
        initiative_item_rejected,
        phases,
        phase_labels,
        phases_undeclared,
        pr_refs: extract_pr_refs(body),
        repos: super::body_push::extract_repos(body),
        source_path: source_path.to_string(),
        content: body.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conv() -> PlanConvention {
        PlanConvention::operator_default()
    }

    fn parse(body: &str) -> ParsedWorkUnit {
        parse_work_unit("test-slug", "plans/test-slug.md", body, &conv())
    }

    // --- slug derivation -----------------------------------------------------

    #[test]
    fn slug_strips_dir_and_extension() {
        assert_eq!(
            slug_from_filename("D:/qontinui-root/plans/2026-06-18-foo-bar.md"),
            "2026-06-18-foo-bar"
        );
        assert_eq!(
            slug_from_filename("plans\\2026-06-18-foo.md"),
            "2026-06-18-foo"
        );
        assert_eq!(slug_from_filename("2026-06-18-foo"), "2026-06-18-foo");
    }

    #[test]
    fn authored_at_from_a_dated_stem() {
        assert_eq!(
            authored_at_from_stem("2026-08-10-plan-and-prompt-library-in-web").as_deref(),
            Some("2026-08-10T00:00:00Z")
        );
        assert_eq!(authored_at_from_stem("merge-queue-report"), None);
        assert_eq!(
            authored_at_from_stem("2026-08-10"),
            None,
            "needs the trailing -"
        );
    }

    /// The undated root `prompts/` stems yield no date rather than a fabricated
    /// one (moved here from `body_push`'s kind-classification test).
    #[test]
    fn authored_at_from_an_undated_prompt_stem_is_none() {
        assert_eq!(
            authored_at_from_stem("feature-pr-failure-reasons-prompt"),
            None
        );
    }

    /// The date prefix is anchored at the stem's start — the same `^` as Phase
    /// A's SQL backfill — so an embedded date does not count, and a stem that
    /// is exactly the date plus the dash still needs a body after it to be
    /// eleven bytes wide.
    #[test]
    fn authored_at_prefix_is_anchored_and_shape_checked() {
        assert_eq!(authored_at_from_stem("feature-2026-01-01-x"), None);
        assert_eq!(authored_at_from_stem("2026-1-01-short-month"), None);
        assert_eq!(authored_at_from_stem("2026_01_01-underscores"), None);
        assert_eq!(
            authored_at_from_stem("2026-09-02-x").as_deref(),
            Some("2026-09-02T00:00:00Z")
        );
    }

    /// A stem with the right shape but an impossible calendar date yields
    /// `None`: coord parses the field as `Option<DateTime<Utc>>` and would
    /// reject the whole upsert on a bogus date, so it must never be sent.
    #[test]
    fn authored_at_rejects_impossible_calendar_dates() {
        assert_eq!(authored_at_from_stem("2026-02-30-bogus"), None);
        assert_eq!(authored_at_from_stem("2026-13-01-x"), None);
        assert_eq!(authored_at_from_stem("2026-00-10-x"), None);
        assert_eq!(authored_at_from_stem("2026-04-31-x"), None);
        assert_eq!(
            authored_at_from_stem("2024-02-29-leap").as_deref(),
            Some("2024-02-29T00:00:00Z"),
            "a real leap day is a real date"
        );
        assert_eq!(authored_at_from_stem("2023-02-29-x"), None);
        assert_eq!(
            authored_at_from_stem("2026-12-31-x").as_deref(),
            Some("2026-12-31T00:00:00Z")
        );
    }

    // --- status tokenization (ported coord edge cases, opaque variant) -------

    #[test]
    fn multiword_in_progress_with_trailing_date() {
        let u = parse("# T\n\n> **Status: IN PROGRESS 2026-05-19.** more prose here\n");
        assert_eq!(u.status, "in_progress");
    }

    #[test]
    fn single_word_status_with_trailing_bold_and_punct() {
        assert_eq!(parse("> **Status: shipped**\n").status, "shipped");
        assert_eq!(parse("> **Status: VETTED.**\n").status, "vetted");
    }

    #[test]
    fn unknown_status_survives_verbatim_not_rejected() {
        // coord would fall back to a token too, but the point here is the
        // status is KEPT (opaque), not dropped/rejected.
        let u = parse("> **Status: IMPLEMENTED 2026-06-19 — PRs open.** body\n");
        assert_eq!(u.status, "implemented");
    }

    #[test]
    fn shipped_decoy_later_in_block_does_not_win() {
        // The lifecycle word is at the START of the stamp; a "Flip to SHIPPED"
        // phrase later in the same block must not override it.
        let body = "# T\n\n> **Status: IMPLEMENTED 2026-06-19.** Flip to SHIPPED once it lands.\n";
        assert_eq!(parse(body).status, "implemented");
    }

    #[test]
    fn absent_status_defaults_to_draft() {
        assert_eq!(parse("# Title only\n\nbody\n").status, "draft");
    }

    #[test]
    fn first_h1_wins_and_status_block_wins() {
        let u = parse("# First\n# Second\n\n> **Status: vetted**\n");
        assert_eq!(u.title.as_deref(), Some("First"));
        assert_eq!(u.status, "vetted");
    }

    #[test]
    fn drafty_does_not_match_draft_boundary() {
        // Boundary check: `drafty` is not `draft`; falls back to the token.
        assert_eq!(parse("> **Status: drafty**\n").status, "drafty");
    }

    // --- depends_on ----------------------------------------------------------

    #[test]
    fn depends_on_extracts_stem_from_status_block() {
        let body = "# T\n\n> **Status: VETTED 2026-06-19.** summary. Depends-On: 2026-06-18-coord-generic-work-unit-primitive.\n";
        assert_eq!(
            parse(body).depends_on,
            vec!["2026-06-18-coord-generic-work-unit-primitive".to_string()]
        );
    }

    #[test]
    fn depends_on_ignores_prose_and_bare_dates_outside_block() {
        // A stem mentioned in the body (not the status block) is NOT a dep.
        let body = "# T\n\n> **Status: vetted**\n\nSee 2026-01-01-some-other-plan in the body.\n";
        assert!(parse(body).depends_on.is_empty());
    }

    // --- pr_refs ---------------------------------------------------------------

    fn pr(repo: &str, pr_number: u32) -> PrRef {
        PrRef {
            repo: repo.to_string(),
            pr_number,
        }
    }

    /// The plan's Phase 4 fixture: a status block naming a bare `<repo>#<n>`
    /// and a GitHub pull URL yields both, in document order.
    #[test]
    fn pr_refs_from_status_block_bare_ref_and_url() {
        let body = "# T\n\n> **Status: SHIPPED 2026-09-01** — qontinui-runner#164, and\n> https://github.com/qontinui/qontinui-web/pull/706.\n\nBody.\n";
        assert_eq!(
            parse(body).pr_refs,
            vec![pr("qontinui-runner", 164), pr("qontinui/qontinui-web", 706)]
        );
    }

    /// The host is matched case-insensitively (`GitHub.com` in a pasted URL);
    /// the owner/repo keep the case they were written in.
    #[test]
    fn pr_refs_url_host_is_case_insensitive() {
        let body = "> **Status: SHIPPED** https://GitHub.com/qontinui/qontinui-web/pull/9\n";
        assert_eq!(parse(body).pr_refs, vec![pr("qontinui/qontinui-web", 9)]);
    }

    /// The SAME strings below the blockquote are prose, not a claim. Mutation
    /// proof: widening [`extract_pr_refs`] to scan `body.lines()` makes this
    /// fail.
    #[test]
    fn pr_refs_ignore_the_same_strings_in_the_body() {
        let body = "# T\n\n> **Status: SHIPPED 2026-09-01**\n> no refs here.\n\nqontinui-runner#164 and https://github.com/qontinui/qontinui-web/pull/706 are discussed.\n> a later quote: qontinui-coord#9\n";
        assert!(parse(body).pr_refs.is_empty(), "{:?}", parse(body).pr_refs);
    }

    /// Two loops find the refs, so document order on one line comes from the
    /// sort, not from the order of the loops. Mutation proof: dropping
    /// `found.sort_by_key` puts the URL first and fails this.
    #[test]
    fn pr_refs_keep_document_order_within_a_line() {
        let body = "> **Status: shipped** qontinui-web#7 https://github.com/o/r/pull/5 x#8\n";
        assert_eq!(
            parse(body).pr_refs,
            vec![pr("qontinui-web", 7), pr("o/r", 5), pr("x", 8)]
        );
    }

    /// `**Status:** SHIPPED` puts the closing `**` before the value. Mutation
    /// proof: dropping the `trim_start_matches` makes the status empty.
    #[test]
    fn status_closed_before_its_value_parses() {
        let parsed = parse("> **Status:** SHIPPED (2026-10-24) qontinui-web#1976\n");
        assert_eq!(parsed.status, "shipped");
        assert_eq!(parsed.pr_refs, vec![pr("qontinui-web", 1976)]);
    }

    /// A host that merely ends in `github.com` is not GitHub; `www.` is.
    #[test]
    fn pr_refs_url_host_has_a_left_boundary() {
        for body in [
            "> **Status: shipped** notgithub.com/o/r/pull/5\n",
            "> **Status: shipped** https://gist.github.com/o/r/pull/5\n",
        ] {
            assert!(parse(body).pr_refs.is_empty(), "{body:?}");
        }
        let body = "> **Status: shipped** https://www.github.com/o/r/pull/5\n";
        assert_eq!(parse(body).pr_refs, vec![pr("o/r", 5)]);
    }

    /// Mutation proof for each: dropping `continues_as_hyphenated_word`, adding
    /// `.` to the owner class, restoring `?` as a boundary or letting the repo
    /// end in punctuation makes the matching input yield a ref.
    #[test]
    fn pr_refs_reject_shapes_that_only_resemble_a_ref() {
        for body in [
            // a numbered heading anchor
            "> **Status: shipped** README#2-setup\n",
            // a long-form markdown file
            "> **Status: shipped** notes.markdown#2\n",
            // `_` neither starts a repo nor bounds one
            "> **Status: shipped** _foo#1\n",
            // a host is not an owner
            "> **Status: shipped** example.com/page#12\n",
            // a URL query is not a boundary
            "> **Status: shipped** https://example.com/a?foo#12 and ?a&foo#13\n",
            // punctuation is not a repo's first or last character
            "> **Status: shipped** post-#277 and ...qontinui-web#5\n",
        ] {
            assert!(
                parse(body).pr_refs.is_empty(),
                "{body:?} -> {:?}",
                parse(body).pr_refs
            );
        }
    }

    /// The right-hand check reads the text after the match, so two adjacent
    /// refs still both count: a consumed right boundary would lose the second.
    #[test]
    fn pr_refs_adjacent_refs_both_count() {
        let body = "> **Status: shipped** qontinui-web#7 qontinui-runner#8, a.b_c#9-\n";
        assert_eq!(
            parse(body).pr_refs,
            vec![
                pr("qontinui-web", 7),
                pr("qontinui-runner", 8),
                pr("a.b_c", 9)
            ]
        );
    }

    #[test]
    fn pr_refs_owner_qualified_hash_ref_kept_as_written() {
        let body = "> **Status: shipped** (qontinui/qontinui-coord#2309)\n";
        assert_eq!(
            parse(body).pr_refs,
            vec![pr("qontinui/qontinui-coord", 2309)]
        );
    }

    #[test]
    fn pr_refs_reject_anchors_fragments_bare_hashes_and_shas() {
        for body in [
            // a markdown anchor into a plan file
            "> **Status: shipped** see plans/x.md#phase-2\n",
            // a numeric anchor on a markdown file
            "> **Status: shipped** see notes.md#2\n",
            // a bare `#<n>` names no repo
            "> **Status: shipped** #12\n",
            "> **Status: shipped** (#12)\n",
            // a URL fragment, numeric or not
            "> **Status: shipped** https://example.com/page#12 and https://example.com/a#top\n",
            // a SHA is never a ref
            "> **Status: shipped** in 5924b76fa\n",
            // not a positive u32
            "> **Status: shipped** qontinui-runner#0 qontinui-runner#99999999999\n",
            // a number glued to a word character
            "> **Status: shipped** qontinui-runner#12abc github.com/o/r/pull/7x\n",
            // a `#` inside a token does not open a second ref
            "> **Status: shipped** a#b#3\n",
        ] {
            assert!(
                parse(body).pr_refs.is_empty(),
                "{body:?} -> {:?}",
                parse(body).pr_refs
            );
        }
    }

    #[test]
    fn pr_refs_dedupe_and_preserve_document_order() {
        let body = "> **Status: shipped** qontinui-coord#5, qontinui-runner#164\n> https://github.com/qontinui/qontinui-web/pull/706/files qontinui-runner#164 qontinui-coord#5\n";
        assert_eq!(
            parse(body).pr_refs,
            vec![
                pr("qontinui-coord", 5),
                pr("qontinui-runner", 164),
                pr("qontinui/qontinui-web", 706)
            ]
        );
    }

    #[test]
    fn pr_refs_absent_without_a_status_block() {
        assert!(parse("# T\n\nqontinui-runner#164\n").pr_refs.is_empty());
    }

    #[test]
    fn depends_on_dedupes_and_preserves_order() {
        let body = "> **Status: vetted. Depends-On: 2026-01-01-a, 2026-01-02-b\n> trailing. Depends-On: 2026-01-01-a, 2026-01-03-c\n\nbody";
        assert_eq!(
            parse(body).depends_on,
            vec![
                "2026-01-01-a".to_string(),
                "2026-01-02-b".to_string(),
                "2026-01-03-c".to_string()
            ]
        );
    }

    // --- phases --------------------------------------------------------------

    #[test]
    fn phases_detect_bold_and_heading_forms_not_prose() {
        let body = "# T\n\n> **Status: in progress 2026-06-19.** Implementing Phase 1 only; gate Phases 2-4.\n\n**Phase 1 — parser.** body\n\n## Phase 2: push client\n\nProse mentioning Phase 1 again should not count.\n";
        let p = parse(body);
        assert_eq!(p.phases.len(), 2);
        assert_eq!(
            p.phases[0],
            ParsedPhase {
                index: 1,
                name: "Phase 1 — parser.".to_string()
            }
        );
        assert_eq!(p.phases[1].index, 2);
        assert_eq!(p.phases[1].name, "Phase 2: push client");
    }

    fn indices(body: &str) -> Vec<u32> {
        parse(body).phases.iter().map(|p| p.index).collect()
    }

    /// Arm B: inside a phase list, a column-0 bullet or ordered item whose bold
    /// text is a phase title. The indented sub-bullet — a title too — is
    /// commentary, not a declaration.
    #[test]
    fn phases_arm_b_list_item_opening_bold_phase() {
        let body = "# T\n\n## Phases\n\n- **Phase 1 — schema.** body\n1. **Phase 2 — wiring** (~40 LOC)\n  - **Phase 9 — nested** indented\n";
        let p = parse(body);
        assert_eq!(indices(body), vec![1, 2]);
        assert_eq!(p.phases[0].name, "Phase 1 — schema.");
        assert_eq!(p.phases[1].name, "Phase 2 — wiring");
    }

    /// Arm B needs a phase list: the same bullets under any other section are
    /// references to phases (corpus: `## 9. What this unblocks`, `## Diagnosis`,
    /// `## 0. What is ALREADY shipped`), not declarations.
    #[test]
    fn phases_arm_b_outside_a_phase_list_does_not_declare() {
        let body = "# T\n\n## 9. What this unblocks\n\n- **Phase 2 — the reaper** (another plan)\n- **Phase 3 — the dashboard**\n";
        assert!(indices(body).is_empty());
    }

    /// Arm C: ordered items in the DIRECT body of a phase-list section; the
    /// section ends at the next heading of any level, and a nested item is not
    /// column 0.
    #[test]
    fn phases_arm_c_numbered_list_under_a_phases_heading() {
        let body = "# T\n\n## 4. Phases\n\n1. **Schema freeze** — author the schemas\n2. Rubric semantics\n   3. nested step\n\n## 5. Risks\n\n7. not a phase\n";
        let p = parse(body);
        assert_eq!(indices(body), vec![1, 2]);
        assert_eq!(p.phases[0].name, "Schema freeze");
        assert_eq!(p.phases[1].name, "Rubric semantics");
    }

    /// Arm C's heading rule is anchored: a heading that merely MENTIONS phases
    /// (measured in the corpus) opens no phase list.
    #[test]
    fn phases_arm_c_ignores_a_heading_that_only_mentions_phases() {
        let body = "# T\n\n## Named follow-ups (deliberately NOT phases)\n\n1. one\n2. two\n";
        assert!(indices(body).is_empty());
    }

    /// Numbered STEPS under a `### Phase N` inside `## Phases` are steps, not
    /// phases: the sub-heading ends the phase list's direct body.
    #[test]
    fn phases_arm_c_steps_under_a_phase_subheading_are_not_phases() {
        let body =
            "# T\n\n## 5. Phases\n\n### Phase 1 — the guard\n\n1. hook\n2. prefilter\n3. message\n";
        assert_eq!(indices(body), vec![1]);
    }

    /// Arm D: a table whose header's first cell is `Phase`. The separator row
    /// and a struck-through row declare nothing; a table under any other
    /// header declares nothing.
    #[test]
    fn phases_arm_d_table_keyed_on_a_phase_header() {
        let body = "# T\n\n| Phase | Deliverable |\n|---|---|\n| 1 | re-export forms |\n| **2** | basis |\n| Phase 3 | label |\n| ~~4~~ | gone |\n\n| # | Claim |\n|---|---|\n| 5 | not a phase |\n";
        let p = parse(body);
        assert_eq!(indices(body), vec![1, 2, 3]);
        assert_eq!(p.phases[0].name, "re-export forms");
    }

    /// A struck-through item is a DROPPED phase: declaring it would give coord a
    /// phase that can never be delivered.
    #[test]
    fn phases_struck_through_items_are_not_declared() {
        let body = "# T\n\n## Phases\n\n0. probe\n1. ~~relay~~ gone\n2. migrate\n3. **~~relay two~~** gone\n";
        assert_eq!(indices(body), vec![0, 2]);
    }

    /// New-arm entries the plan itself marks as not delivered by it do not
    /// declare (corpus shapes: `(not scheduled)`, `(deferred)`, `SPLIT to a
    /// follow-up plan`, a `DELEGATED` row, a `Not built` status in a later
    /// column, a struck name cell). The marker is read over the whole item or
    /// row, not only its name.
    #[test]
    fn phases_marked_not_delivered_are_not_declared() {
        let body = "# T\n\n## Phases\n\n- **Phase 1 — schema**\n- **Phase 4 (not scheduled)** later\n- **Phase 6 — relay** (deferred)\n7. **Relay** — SPLIT to a follow-up plan\n\n| Phase | Work | State |\n|---|---|---|\n| 2 | wiring | open |\n| **3 — further instances (DELEGATED to their own plans)** | x | |\n| 5 | audit | Not built |\n| 8 | ~~gone~~ | |\n";
        assert_eq!(indices(body), vec![1, 2]);
    }

    /// Fenced code and blockquotes never declare — a fenced example of the
    /// grammar, or status narration, is not a phase list.
    #[test]
    fn phases_fences_and_blockquotes_do_not_declare() {
        let body = "# T\n\n> **Phase 4 is HELD**, not forgotten.\n\n```\n## Phase 7\n**Phase 8 — example**\n| Phase | x |\n|---|---|\n| 9 | y |\n```\n\n~~~\n- **Phase 6 — example**\n~~~\n";
        assert!(indices(body).is_empty());
    }

    /// A fence closes only on the SAME character, at least as long, with no
    /// info string — so a four-backtick block quoting a three-backtick
    /// example, or a `~~~` line inside a backtick block, does not end it early.
    #[test]
    fn phases_fences_close_only_on_a_matching_fence() {
        let body = "# T\n\n````md\n```\n## Phase 7\n```\n## Phase 8\n````\n\n```\n~~~\n## Phase 9\n```rust\n## Phase 10\n```\n\n## Phase 1\n";
        assert_eq!(indices(body), vec![1]);
    }

    /// A fence still open at the end of the plan is a mis-nesting, not code:
    /// reading the rest of the plan as fenced would drop every later phase.
    #[test]
    fn phases_an_unclosed_trailing_fence_is_not_a_fence() {
        let body = "# T\n\n```md\nexample\n\n## Phase 3 — after a stray fence\n";
        assert_eq!(indices(body), vec![3]);
    }

    /// Arm C's list ends at a bold phase TITLE line: the numbered items after
    /// `**Phase 1 — x**` are that phase's steps. A bold SENTENCE about a phase
    /// (`**Phase 0 is a gate**`) does not end it.
    #[test]
    fn phases_arm_c_steps_under_a_bold_phase_title_are_not_phases() {
        let body = "# T\n\n## Phases\n\n**Phase 1 — the guard**\n\n1. hook\n2. prefilter\n3. message\n4. register\n";
        assert_eq!(indices(body), vec![1]);
        let body = "# T\n\n## Phases\n\n**Phase 0 is a gate, not a step.**\n\n0. probe\n1. build\n";
        assert_eq!(indices(body), vec![0, 1]);
    }

    /// A phase list is the section's FIRST column-0 list: a column-0 bold
    /// pseudo-heading (`**Definition of done**`) or a column-0 paragraph after
    /// the first item ends it, so later numbered lists in the same section are
    /// not phases.
    #[test]
    fn phases_arm_c_list_ends_at_a_bold_line_or_a_paragraph() {
        let body =
            "# T\n\n## Phases\n\n1. build\n2. ship\n\nThen, once it lands:\n\n1. a\n2. b\n3. c\n";
        assert_eq!(indices(body), vec![1, 2]);
        let body = "# T\n\n## 6. Phases\n\n**Definition of done, corrected**\n\n1. a\n2. b\n3. c\n";
        assert!(indices(body).is_empty());
    }

    /// Headings that negate phases or name specific ones open no phase list.
    #[test]
    fn phases_arm_c_refuses_negating_and_specific_phase_headings() {
        for heading in [
            "### Not phases",
            "## Deferred phases",
            "## Why Phases 6 and 7 have not landed",
            "## Phases 4–5 remain DEFERRED",
            "## Phases A and B, if the operator picks A",
        ] {
            let body = format!("# T\n\n{heading}\n\n1. one\n2. two\n");
            assert!(indices(&body).is_empty(), "{heading} opened a phase list");
        }
    }

    /// Arm B declares only a phase TITLE, never a bold sentence about a phase.
    #[test]
    fn phases_arm_b_refuses_bold_sentences_about_a_phase() {
        let body = "# T\n\n## Phases\n\n- **Phase 3's check could ossify** x\n- **Phase 2.2 automatic re-stamping narrows** y\n- **Phase 1.1 may queue rather than land**\n";
        assert!(indices(body).is_empty());
    }

    /// Arm A strips a heading's section enumerator: `## 5. Phase 0 — x`.
    #[test]
    fn phases_heading_with_a_section_enumerator_declares() {
        let body = "# T\n\n## 5. Phase 0 — measure\n\n## 6. Phase 1 — build\n";
        let p = parse(body);
        assert_eq!(indices(body), vec![0, 1]);
        assert_eq!(p.phases[0].name, "Phase 0 — measure");
    }

    /// Arm D names: the first cell's own text wins, a Status column is skipped,
    /// and a later heading renames a phase a table row named first. `0.5` and
    /// `7(a)` are sub-items, `4 – 6` and `5—6` are ranges and `33 of 52 …` is a
    /// count, so none declares its leading integer; `8 (coord)` is named
    /// `coord`, parentheses balanced.
    #[test]
    fn phases_arm_d_names_and_heading_precedence() {
        let body = "# T\n\n| Phase | Status | Deliverable |\n|---|---|---|\n| 1 | SHIPPED | Foundation |\n| **2a — base theory doc** | open | x |\n| 3 | open | y |\n| 0.5 | open | sub-item |\n| 4 – 6 | open | range |\n| 5—6 | open | range |\n| 33 of 52 rustc units | open | timing |\n| 7(a) | open | sub-item |\n| 8 (coord) | open | z |\n\n### Phase 3 — the real name\n";
        let p = parse(body);
        let got: Vec<(u32, &str)> = p
            .phases
            .iter()
            .map(|x| (x.index, x.name.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                (1, "Foundation"),
                (2, "base theory doc"),
                (3, "Phase 3 — the real name"),
                (8, "coord")
            ]
        );
    }

    /// An index an arm B-D entry refuses (struck, or marked not delivered) is
    /// not re-declared by another list or table mentioning the same number —
    /// only an explicit `Phase N` heading can declare it. A LETTERED refusal
    /// (`3b (deferred)`) refuses nothing: phase 3 itself stands.
    #[test]
    fn phases_a_refused_index_is_not_redeclared_elsewhere() {
        let body = "# T\n\n| Phase | Outcome |\n|---|---|\n| 1 | built |\n| 4 | deferred |\n| 3b | x (deferred) |\n\n## Security\n\n| Phase | Touches credentials? |\n|---|---|\n| 3 | no |\n| 4 | yes |\n";
        assert_eq!(indices(body), vec![1, 3]);
        let body = "# T\n\n| Phase | Outcome |\n|---|---|\n| 4 | deferred |\n\n## Phase 4 — the real heading\n";
        assert_eq!(indices(body), vec![4]);
    }

    /// A phase title struck after its prefix was dropped:
    /// `**Phase 1 — ~~make it~~ ALREADY EXECUTED**`.
    #[test]
    fn phases_a_title_struck_after_its_prefix_is_not_declared() {
        let body = "# T\n\n## Phases\n\n- **Phase 1 — ~~make it~~ ALREADY EXECUTED BY A PEER**\n- **Phase 2 — the remaining work**\n";
        assert_eq!(indices(body), vec![2]);
    }

    /// The not-delivered wording the corpus actually uses.
    #[test]
    fn phases_not_delivered_wording_from_the_corpus() {
        let body = "# T\n\n## Phases\n\n1. build\n2. frontend. **NOT NEEDED**; do not open a web PR\n3. polish (optional, later)\n4. rollout — likely its own plan\n5. migration — MOOT\n";
        assert_eq!(indices(body), vec![1]);
    }

    /// A list introduced by a procedure's `…:` is the procedure's steps: only
    /// an explicit phase title declares from it.
    #[test]
    fn phases_a_procedure_list_is_not_a_phase_list() {
        let body = "# T\n\n### Phasing (one PR per table)\n\nFor each allowlisted object:\n\n1. write the revision\n2. run it\n3. check\n";
        assert!(indices(body).is_empty());
        let body = "# T\n\n## Phases\n\nIn order:\n\n1. **Phase 1 — schema**\n2. wiring\n";
        assert_eq!(indices(body), vec![1]);
    }

    /// A section whose introduction says its phases do not exist, or were
    /// superseded, opens no phase list.
    #[test]
    fn phases_a_section_whose_intro_disowns_its_list() {
        let body = "# T\n\n## Phases\n\n> These phases describe Option A only. Under Option B, Phases 1-4 do not exist.\n\n- **Phase 1 — a**\n- **Phase 2 — b**\n";
        assert!(indices(body).is_empty());
    }

    /// A phase TITLE outranks a sentence for the same index, wherever each
    /// appears: `Phase 4 — tests` renames an earlier `Phase 4 gap, verified`.
    #[test]
    fn phases_a_title_outranks_a_sentence_for_the_name() {
        let body = "# T\n\n**Phase 4 gap, verified** in review.\n\n## Phase 4 — tests\n";
        let p = parse(body);
        assert_eq!(indices(body), vec![4]);
        assert_eq!(p.phases[0].name, "Phase 4 — tests");
    }

    /// Coord finding f4812a7f: a column-0 PROSE line that merely opens with a
    /// bold phase mention — here a wrapped paragraph line citing ANOTHER plan's
    /// Phase 6 — is a sentence about a phase, not a phase title. Declaring it
    /// gave the unit phases [1,2,6,3] and pinned phases_remaining at [6].
    #[test]
    fn phases_bold_phase_mention_opening_a_prose_line_is_not_a_title() {
        let body = "# T\n\n## Phase 1 — a\n\nx\n\n**Phase 6**, near-verbatim. **Resolved 2026-09-26: deliver it here** (see \"Vet\nfindings\").\n\n## Phase 2 — b\n\ny\n\n## Phase 3 — c\n";
        assert_eq!(indices(body), vec![1, 2, 3]);
    }

    /// Variants of f4812a7f: the bare bold `**Phase N**` followed on the same
    /// line by `,`, `.`, or a lowercase word is a noun phrase in a sentence.
    #[test]
    fn phases_bold_bare_phase_followed_by_sentence_prose_does_not_declare() {
        for line in [
            "**Phase 6** of the other plan covers this.",
            "**Phase 6**, near-verbatim.",
            "**Phase 6**. That is the other plan.",
            "**Phase 6**; see below.",
        ] {
            let body = format!("# T\n\n## Phase 1 — a\n\n{line}\n\n## Phase 2 — b\n");
            assert_eq!(indices(&body), vec![1, 2], "line: {line}");
        }
    }

    /// Lettered bare spans, either case, are mentions too: `**Phase 6a**, …`
    /// and `**Phase 6B**, …` declare nothing.
    #[test]
    fn phases_bold_lettered_bare_phase_followed_by_sentence_prose_does_not_declare() {
        for line in [
            "**Phase 6a**, near-verbatim.",
            "**Phase 6B**, near-verbatim.",
        ] {
            let body = format!("# T\n\n## Phase 1 — a\n\n{line}\n\n## Phase 2 — b\n");
            assert_eq!(indices(&body), vec![1, 2], "line: {line}");
        }
    }

    /// `**Phase 2**.` alone on its line is read as a one-word sentence, not a
    /// title — the bare span is followed by sentence punctuation.
    #[test]
    fn phases_bold_bare_phase_then_period_alone_is_a_sentence_and_does_not_declare() {
        assert_eq!(indices("# T\n\n## Phase 1 — a\n\n**Phase 2**.\n"), vec![1]);
    }

    /// A bold-mention sentence in a `## Phases` intro must not disown the
    /// section: `deferred` / `separate plan` in it would otherwise drop the
    /// section's phase table (review of the f4812a7f fix).
    #[test]
    fn phases_bold_mention_in_a_phases_intro_does_not_disown_the_section() {
        let body = "# T\n\n## Phases\n\n**Phase 4** is deferred to a separate plan.\n\n| Phase | Work |\n|---|---|\n| 1 | schema |\n| 2 | wiring |\n";
        assert_eq!(indices(body), vec![1, 2]);
    }

    /// A bold-mention sentence is inert: in a section intro or between list
    /// items it changes the phase-list state exactly as a blank line would —
    /// it neither becomes the intro (which would un-procedure a `…:` list) nor
    /// ends a list.
    #[test]
    fn phases_bold_mention_is_inert_like_a_blank_line() {
        let mention = "**Phase 9** of the other plan, cited.";
        for template in [
            // In the intro: the procedure intro must still govern the list.
            "# T\n\n## Phases\n\nFor each object:\n\nLINE\n\n1. probe\n2. build\n",
            // Between list items: the list must neither end nor change.
            "# T\n\n## Phases\n\n- **Phase 1 — a**\nLINE\n- **Phase 2 — b**\n3. c\n",
        ] {
            let with = template.replace("LINE", mention);
            let blank = template.replace("LINE", "");
            assert_eq!(indices(&with), indices(&blank), "template: {template}");
        }
        assert_eq!(
            indices(
                "# T\n\n## Phases\n\nFor each object:\n\nLINE\n\n1. probe\n2. build\n"
                    .replace("LINE", mention)
                    .as_str()
            ),
            Vec::<u32>::new()
        );
        assert_eq!(
            indices(
                "# T\n\n## Phases\n\n- **Phase 1 — a**\nLINE\n- **Phase 2 — b**\n3. c\n"
                    .replace("LINE", mention)
                    .as_str()
            ),
            vec![1, 2, 3]
        );
    }

    /// The f4812a7f rule leaves real bold titles alone: a bare bold phase
    /// alone on its line, or followed by a title separator, a parenthetical,
    /// or a capitalised name, still declares.
    #[test]
    fn phases_bold_bare_phase_titles_still_declare() {
        for (line, name) in [
            ("**Phase 2**", "Phase 2"),
            ("**Phase 2**  ", "Phase 2"),
            ("**Phase 2**:", "Phase 2"),
            ("**Phase 2:** description", "Phase 2:"),
            ("**Phase 2** — make X", "Phase 2"),
            ("**Phase 2 — make X**", "Phase 2 — make X"),
            ("**Phase 2 — Title** (small)", "Phase 2 — Title"),
            ("**Phase 2** (small)", "Phase 2"),
            ("**Phase 2** Make X", "Phase 2"),
        ] {
            let body = format!("# T\n\n{line}\n");
            let p = parse(&body);
            assert_eq!(indices(&body), vec![2], "line: {line}");
            assert_eq!(p.phases[0].name, name, "line: {line}");
        }
    }

    /// A backtick fence's info string may not contain a backtick, so
    /// ```` ```x` ```` is not a fence and does not hide what follows.
    #[test]
    fn phases_a_backtick_info_string_with_a_backtick_is_not_a_fence() {
        let body = "# T\n\n```x` inline\n\n## Phase 1 — real\n\n```\n";
        assert_eq!(indices(body), vec![1]);
    }

    /// A phase-list section whose introduction marks it not delivered by this
    /// plan opens no list.
    #[test]
    fn phases_a_section_intro_marked_not_delivered_opens_no_list() {
        let body = "# T\n\n## Phases\n\nDeferred to a follow-up plan.\n\n1. a\n2. b\n";
        assert!(indices(body).is_empty());
        // Its tables declare nothing either, until the next heading.
        let body = "# T\n\n## Phases\n\nThese phases were superseded.\n\n| Phase | Work |\n|---|---|\n| 1 | a |\n\n## Now\n\n| Phase | Work |\n|---|---|\n| 2 | b |\n";
        assert_eq!(indices(body), vec![2]);
    }

    /// Corpus wording for work done elsewhere or not at all: `shipping
    /// separately`, `(separate)`, `already exist`.
    #[test]
    fn phases_separate_and_already_existing_work_is_not_declared() {
        let body = "# T\n\n## Phases\n\n1. **(Layer 1 — shipping separately, prerequisite)**\n2. build\n3. **(separate)** scope TBD\n4. **Gates already exist.**\n";
        assert_eq!(indices(body), vec![2]);
    }

    /// An enumerated heading naming a LETTERED phase (`### A. Phase 1e`) is
    /// another plan's sub-phase, not this plan's phase 1.
    #[test]
    fn phases_an_enumerated_lettered_heading_does_not_declare() {
        let body = "# T\n\n### A. Phase 1e: extend Phase 1d\n\n## 2. Phase 2 — real\n";
        assert_eq!(indices(body), vec![2]);
        // Scope: only an ENUMERATED heading is affected. An un-enumerated
        // `### Phase 1e` declares 1, as it always has; an enumerated lettered
        // phase of the plan's own is a miss, the accepted direction.
        assert_eq!(indices("# T\n\n### Phase 1e — x\n"), vec![1]);
        assert!(indices("# T\n\n## 3. Phase 2b — x\n").is_empty());
    }

    /// A phase list's own title outranks a later report heading ABOUT the
    /// phase, and a table in the phase section outranks one elsewhere — but a
    /// refused index a heading declares is still kept.
    #[test]
    fn phases_name_ranks_list_titles_over_report_sentences() {
        let body = "# T\n\n## Divergent design for B\n\n| Phase | Work |\n|---|---|\n| 1 | the design not taken |\n\n## Phases\n\n| Phase | Work |\n|---|---|\n| 1 | the real phase |\n\n- **Phase 2 — remove engineering**\n\n## Phase 2 execution record (2026-08-16)\n";
        let p = parse(body);
        let got: Vec<(u32, &str)> = p
            .phases
            .iter()
            .map(|x| (x.index, x.name.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![(1, "the real phase"), (2, "Phase 2 — remove engineering")]
        );
        let body = "# T\n\n## Phase 4 execution record\n\n| Phase | Outcome |\n|---|---|\n| 4 | deferred |\n";
        assert_eq!(indices(body), vec![4]);
        // The rename does not cost the heading's protection: a section row
        // renames phase 4, a later table refuses it, and it stays — declared by
        // a heading, whatever name won (`by_heading`, not the name's rank).
        let body = "# T\n\n## Phase 4 execution record\n\n## Phases\n\n| Phase | Work |\n|---|---|\n| 4 | tests |\n\n## Later\n\n| Phase | Outcome |\n|---|---|\n| 4 | deferred |\n";
        let p = parse(body);
        let got: Vec<(u32, &str)> = p
            .phases
            .iter()
            .map(|x| (x.index, x.name.as_str()))
            .collect();
        assert_eq!(got, vec![(4, "tests")]);
    }

    /// Regression for the measured unit (`cf9ae0b2`): the parser used to
    /// record only `{0}` from the bold `**Phase 0 is a gate, not a step.**`
    /// line. The plan's real declaration is the numbered list under
    /// `## 4. Phases` — `0.` … `5.`, with `1.` struck through as DROPPED —
    /// which is exactly what its own status block reports.
    #[test]
    fn golden_measured_unit_declares_phases_0_2_3_4_5() {
        let body = include_str!(
            "fixtures/2026-09-04-coord-jetstream-durable-consumers-redis-subscriber-migration.md"
        );
        let u = parse_work_unit(
            "2026-09-04-coord-jetstream-durable-consumers-redis-subscriber-migration",
            "plans/2026-09-04-coord-jetstream-durable-consumers-redis-subscriber-migration.md",
            body,
            &conv(),
        );
        let got: Vec<u32> = u.phases.iter().map(|p| p.index).collect();
        assert_eq!(got, vec![0, 2, 3, 4, 5], "phases: {:?}", u.phases);
        assert!(u.phase_labels.is_empty(), "labels: {:?}", u.phase_labels);
        assert!(u.phases_undeclared.is_empty(), "{:?}", u.phases_undeclared);
    }

    // --- lettered phases and undeclarable titles (plan
    // `2026-11-09-lettered-phase-headings-never-reach-coords-phase-declaration`,
    // Phase 2) ------------------------------------------------------------------

    fn labels(body: &str) -> Vec<String> {
        parse(body)
            .phase_labels
            .iter()
            .map(|p| p.label.clone())
            .collect()
    }

    /// The census unit's shape (`baed3c9e`): `### Phase 0 …` then `### Phase A:`
    /// through `### Phase F:`. Before D1 the six lettered headings declared
    /// nothing, so coord saw a one-phase plan. Now `phases` stays `[0]` and the
    /// letters are declared as labels, each named by its heading.
    #[test]
    fn phases_census_shape_declares_index_0_and_labels_a_to_f() {
        let body = "# T\n\n## 4. Phases\n\n### Phase 0 (implementation session, read-only, ≤ 1 h): re-verify before building\n\nx\n\n### Phase A: presence history\n\n### Phase B: split the census\n\n### Phase C: device-relative freshness\n\n### Phase D: the reader\n\n### Phase E: the detector\n\n### Phase F: close out\n";
        let u = parse(body);
        assert_eq!(indices(body), vec![0]);
        assert_eq!(labels(body), vec!["A", "B", "C", "D", "E", "F"]);
        assert_eq!(
            u.phase_labels[0],
            ParsedLabelPhase {
                label: "A".to_string(),
                name: "Phase A: presence history".to_string(),
            }
        );
        assert_eq!(u.phase_labels[5].name, "Phase F: close out");
        assert!(u.phases_undeclared.is_empty(), "{:?}", u.phases_undeclared);
    }

    /// A letter plus digits is one label (`C1`, `R2`), in heading and bold
    /// form, enumerated or not. A digit-plus-letter sub-phase (`1B`) still
    /// declares its integer and no label — unchanged by D1.
    #[test]
    fn phases_letter_digit_labels_declare_as_written() {
        let body = "# T\n\n### Phase C1 — first half\n\n### Phase C2: second half\n\n**Phase R2 — the bold one**\n\n## 5. Phase T3 — enumerated\n\n### Phase 1B — numeric sub-phase\n";
        assert_eq!(labels(body), vec!["C1", "C2", "R2", "T3"]);
        assert_eq!(indices(body), vec![1]);
    }

    /// `Phase D.3` is a cross-reference to another plan's sub-phase (corpus:
    /// `2026-05-31-rebase-restack-action-effect-signatures-plan` §6.7): it
    /// declares no label, no index, and is not reported as undeclared.
    #[test]
    fn phases_dotted_label_cross_reference_declares_nothing() {
        let body = "# T\n\n### 6.7 Phase D.3 (the other plan's sub-phase)\n";
        let u = parse(body);
        assert!(u.phase_labels.is_empty(), "{:?}", u.phase_labels);
        assert!(u.phases.is_empty(), "{:?}", u.phases);
        assert!(u.phases_undeclared.is_empty(), "{:?}", u.phases_undeclared);
        // A label followed by a `.` that ends the title is still a label.
        assert_eq!(labels("# T\n\n### Phase D. The reader\n"), vec!["D"]);
    }

    /// Edge shapes, each with its stated outcome:
    /// - `Phase A/B testing` — label `A` (the `/` is a boundary), named by the
    ///   heading at sentence rank;
    /// - `Phase ordering` — nothing: a lower-case section word, never reported;
    /// - `Phase Ordering` — no label (`O` runs into `rdering`), reported as
    ///   undeclared `Ordering` (D3: a capitalised title token neither grammar
    ///   reads);
    /// - `Phase B's check` — label `B` (the apostrophe is a boundary), exactly
    ///   as `### Phase 3's check` declares 3 at arm A.
    #[test]
    fn phases_label_edge_shapes_have_their_stated_outcomes() {
        let cases: [(&str, &[&str], &[&str]); 4] = [
            ("### Phase A/B testing", &["A"], &[]),
            ("### Phase ordering", &[], &[]),
            ("### Phase Ordering", &[], &["Ordering"]),
            ("### Phase B's check", &["B"], &[]),
        ];
        for (line, want_labels, want_undeclared) in cases {
            let body = format!("# T\n\n{line}\n");
            let u = parse(&body);
            assert_eq!(labels(&body), want_labels, "{line}");
            assert_eq!(u.phases_undeclared, want_undeclared, "{line}");
            assert!(u.phases.is_empty(), "{line}");
        }
        let u = parse("# T\n\n### Phase A/B testing\n");
        assert_eq!(u.phase_labels[0].name, "Phase A/B testing");
    }

    /// A bare bold label span continued as sentence prose is a citation, as
    /// `**Phase 6**, near-verbatim.` is (coord finding f4812a7f): no label and
    /// no undeclared token. It still ends a phase list as any column-0 bold
    /// line naming no number did before labels existed (see
    /// `phases_a_lettered_bold_line_leaves_numeric_output_unchanged`).
    #[test]
    fn phases_bold_bare_label_followed_by_sentence_prose_declares_no_label() {
        for line in [
            "**Phase A**, near-verbatim.",
            "**Phase C1** of the other plan covers this.",
            "**Phase B**; see below.",
        ] {
            let body = format!("# T\n\n## Phase 1 — a\n\n{line}\n\n## Phase 2 — b\n");
            let u = parse(&body);
            assert!(u.phase_labels.is_empty(), "{line}: {:?}", u.phase_labels);
            assert!(u.phases_undeclared.is_empty(), "{line}");
            assert_eq!(indices(&body), vec![1, 2], "{line}");
        }
        // A bare bold label that IS a title still declares.
        for (line, name) in [
            ("**Phase A**", "Phase A"),
            ("**Phase A — make X**", "Phase A — make X"),
            ("**Phase A:** description", "Phase A:"),
        ] {
            let u = parse(&format!("# T\n\n{line}\n"));
            assert_eq!(u.phase_labels.len(), 1, "{line}");
            assert_eq!(u.phase_labels[0].name, name, "{line}");
        }
    }

    /// Numeric output is byte-identical to the pre-label parser on a lettered
    /// bold line: a column-0 `**Phase A …` line (a sentence, a bare citation,
    /// or a title) ends the phase list exactly as it did when it named no
    /// phase at all, so the numbered items after it are steps, not phases.
    /// Fails if a label sentence or citation leaves the list armed.
    #[test]
    fn phases_a_lettered_bold_line_leaves_numeric_output_unchanged() {
        for line in [
            "**Phase A is a gate** before anything.",
            "**Phase A**, near-verbatim.",
            "**Phase A — the title**",
        ] {
            let body = format!("# T\n\n## Phases\n\n{line}\n\n1. schema\n2. wiring\n");
            assert!(
                indices(&body).is_empty(),
                "{line}: {:?}",
                parse(&body).phases
            );
        }
        // An INDENTED lettered bold line changes nothing, as before.
        let body = "# T\n\n## Phases\n\n1. schema\n  **Phase A is a gate**\n2. wiring\n";
        assert_eq!(indices(body), vec![1, 2]);
    }

    /// D3: a capitalised title token that neither grammar reads is REPORTED,
    /// deduped, in document order — never declared as a phase or a label. A
    /// sentence (`Phase Two is …`), a lower-case word and a bold citation are
    /// not reported.
    #[test]
    fn phases_an_undeclarable_title_is_reported_not_declared() {
        let body = "# T\n\n## Phase 1 — a\n\n### Phase Two — the second\n\n## Phase II: roman\n\n**Phase AB — two letters**\n\n### Phase Two — again\n\n### Phase Two is a sentence\n\n### Phase ordering\n\n**Phase Three**, cited in prose.\n";
        let u = parse(body);
        assert_eq!(u.phases_undeclared, vec!["Two", "II", "AB"]);
        assert!(u.phase_labels.is_empty(), "{:?}", u.phase_labels);
        assert_eq!(indices(body), vec![1]);
        // `Phase Two —` alone, the plan's own example.
        assert_eq!(
            parse("# T\n\n### Phase Two —\n").phases_undeclared,
            vec!["Two"]
        );
    }

    /// The undeclared list is capped, so one odd plan cannot grow the key.
    #[test]
    fn phases_undeclared_is_capped() {
        let body: String = (0..PHASES_UNDECLARED_CAP + 4)
            .map(|i| format!("### Phase Tok{i} — x\n\n"))
            .collect();
        let u = parse(&format!("# T\n\n{body}"));
        assert_eq!(u.phases_undeclared.len(), PHASES_UNDECLARED_CAP);
        assert_eq!(u.phases_undeclared[0], "Tok0");
        assert_eq!(
            u.phases_undeclared[PHASES_UNDECLARED_CAP - 1],
            format!("Tok{}", PHASES_UNDECLARED_CAP - 1)
        );
    }

    /// Labels are read at arm A only: list items and phase-table rows stay
    /// numeric (D1), and fenced code and blockquotes declare and report
    /// nothing, as for numbers.
    #[test]
    fn phases_labels_come_from_arm_a_only() {
        let body = "# T\n\n## Phases\n\n- **Phase A — schema**\n- **Phase B — wiring**\n\n| Phase | Work |\n|---|---|\n| A | x |\n| Phase C | y |\n\n> **Phase D — status narration**\n\n```\n### Phase E — example\n### Phase Two — example\n```\n";
        let u = parse(body);
        assert!(u.phase_labels.is_empty(), "{:?}", u.phase_labels);
        assert!(u.phases_undeclared.is_empty(), "{:?}", u.phases_undeclared);
        assert!(u.phases.is_empty(), "{:?}", u.phases);
    }

    /// A label is deduped keeping its FIRST position, and a later title
    /// outranks an earlier sentence for its name, exactly as for an index.
    #[test]
    fn phases_a_label_title_outranks_a_sentence_and_keeps_first_position() {
        let body = "# T\n\n**Phase A gap, verified** in review.\n\n## Phase B — b\n\n## Phase A — tests\n\n### Phase A execution record\n";
        let u = parse(body);
        let got: Vec<(&str, &str)> = u
            .phase_labels
            .iter()
            .map(|p| (p.label.as_str(), p.name.as_str()))
            .collect();
        assert_eq!(got, vec![("A", "Phase A — tests"), ("B", "Phase B — b")]);
    }

    /// A measuring tool, not a check: prints, per dated plan in a directory,
    /// what the REAL parser declares — one
    /// `phase_census_row<TAB><file><TAB><i,j,...><TAB>[names]<TAB><labels><TAB><undeclared>`
    /// line each — then a summary line counting plans (including lettered,
    /// mixed and undeclared plans), and separately every entry it could not
    /// read (a directory-entry error, or a file that is unreadable or not
    /// UTF-8). To measure a grammar change for gained AND lost indices, run it
    /// on both parsers and diff only the first four tab-separated columns of
    /// the row lines (file, indices, names). On a parser that predates
    /// `DetectedPhases` (`detect_phases` returning `Vec<ParsedPhase>`), run the
    /// pre-change body of this test: this one does not compile there. Point `QONTINUI_PHASE_CENSUS_DIR` at a `plans/` directory and
    /// run `cargo test -- phase_census --ignored --nocapture`.
    #[test]
    #[ignore = "measuring tool: reads QONTINUI_PHASE_CENSUS_DIR, prints and returns when it is unset"]
    fn phase_census() {
        let Ok(dir) = std::env::var("QONTINUI_PHASE_CENSUS_DIR") else {
            println!("phase_census: set QONTINUI_PHASE_CENSUS_DIR to a plans/ directory");
            return;
        };
        let mut skipped = 0;
        let mut names: Vec<String> = Vec::new();
        for entry in std::fs::read_dir(&dir).expect("readable plans dir") {
            let Ok(entry) = entry else {
                skipped += 1;
                continue;
            };
            let name = entry.file_name().to_string_lossy().to_string();
            if name
                .strip_suffix(".md")
                .is_some_and(|stem| authored_at_from_stem(stem).is_some())
            {
                names.push(name);
            }
        }
        names.sort();
        let (mut plans, mut zero, mut one, mut many) = (0, 0, 0, 0);
        // Label and undeclared counts (plan
        // `2026-11-09-lettered-phase-headings-never-reach-coords-phase-declaration`,
        // Phase 0 step 1): plans declaring any label, plans mixing numbers and
        // labels, total labels declared, plans reporting an undeclared token,
        // and total undeclared tokens.
        let (mut lettered, mut mixed, mut label_total) = (0, 0, 0);
        let (mut with_undeclared, mut undeclared_total) = (0, 0);
        for name in names {
            let Ok(body) = std::fs::read_to_string(std::path::Path::new(&dir).join(&name)) else {
                skipped += 1;
                continue;
            };
            plans += 1;
            let got = detect_phases(&body);
            match got.phases.len() {
                0 => zero += 1,
                1 => one += 1,
                _ => many += 1,
            }
            if !got.labels.is_empty() {
                lettered += 1;
                if !got.phases.is_empty() {
                    mixed += 1;
                }
            }
            label_total += got.labels.len();
            if !got.undeclared.is_empty() {
                with_undeclared += 1;
            }
            undeclared_total += got.undeclared.len();
            let indices: Vec<String> = got.phases.iter().map(|p| p.index.to_string()).collect();
            let phase_names: Vec<&str> = got.phases.iter().map(|p| p.name.as_str()).collect();
            let label_keys: Vec<&str> = got.labels.iter().map(|p| p.label.as_str()).collect();
            println!(
                "phase_census_row\t{name}\t{}\t{phase_names:?}\t{}\t{}",
                indices.join(","),
                label_keys.join(","),
                got.undeclared.join(",")
            );
        }
        println!(
            "phase_census plans={plans} skipped={skipped} zero={zero} one={one} two_or_more={many} \
             lettered={lettered} mixed={mixed} labels={label_total} \
             with_undeclared={with_undeclared} undeclared={undeclared_total}"
        );
    }

    // --- area ------------------------------------------------------------------

    fn rej(value: impl Into<String>) -> HeaderDecl {
        HeaderDecl::Rejected(HeaderRejection::NotKebab(value.into()))
    }

    /// The shared fixture list pinning [`is_kebab_case`] to coord's grammar,
    /// `[a-z0-9]+(-[a-z0-9]+)*`. The rejected half is exactly what the looser
    /// `^[a-z0-9][a-z0-9-]*$` would have admitted (`a--b`, `a-`) plus the
    /// shapes the plan corpus actually produced (`agent_worktree`, prose).
    const KEBAB_ACCEPTED: &[&str] = &[
        "a",
        "0",
        "a1",
        "ci-runners",
        "coord-tests",
        "published-parity",
        "domain-cost-ledger",
        "new-project-initiation",
        "fleet-tooling",
        "v2-api-3",
    ];
    const KEBAB_REJECTED: &[&str] = &[
        "",
        "a--b",
        "a-",
        "-a",
        "-",
        "A",
        "Published-Parity",
        "agent_worktree",
        "a b",
        "a.b",
        "ümlaut",
        "`x`",
    ];

    #[test]
    fn kebab_predicate_matches_coords_grammar() {
        for ok in KEBAB_ACCEPTED {
            assert!(is_kebab_case(ok), "{ok:?} must be accepted");
        }
        for bad in KEBAB_REJECTED {
            assert!(!is_kebab_case(bad), "{bad:?} must be rejected");
        }
    }

    /// The same fixture list, driven through the extractor: every accepted
    /// value resolves whether bold, un-bolded or backticked, and every rejected
    /// non-empty value comes back verbatim as `Rejected` — never normalised.
    #[test]
    fn extract_area_applies_the_kebab_fixtures() {
        for ok in KEBAB_ACCEPTED {
            for line in [
                format!("> **Area:** `{ok}`"),
                format!("> Area: {ok}"),
                format!("> **Area:** {ok}."),
            ] {
                let body = format!("# T\n\n> **Status: DRAFT.**\n{line}\n");
                assert_eq!(
                    extract_area(&body),
                    HeaderDecl::Accepted(ok.to_string()),
                    "{line:?}"
                );
            }
        }
        for bad in [
            "a--b",
            "a-",
            "-a",
            "A",
            "agent_worktree",
            "Published-Parity",
        ] {
            let body = format!("# T\n\n> **Status: DRAFT.**\n> **Area:** `{bad}`\n");
            assert_eq!(extract_area(&body), rej(bad.to_string()), "{bad:?}");
        }
    }

    /// Every status-blockquote `Area:` line but one on `qontinui-dev-notes`
    /// `origin/main` as of 2026-09-22 (`86208321`, plus the
    /// `2026-08-31-published-build-parity-check` line added by `171b0398`),
    /// verbatim, each under the status line it sits beneath in its plan. The
    /// twelfth, the parity plan's own head, is tested verbatim by
    /// `inline_code_area_mention_is_not_a_key` below instead, because its point
    /// is the inline-code mention that precedes the real key. Re-measure with
    /// `git grep -n 'Area:' origin/main -- plans/` filtered to the status block.
    const STATUS_BLOCK_AREA_FIXTURES: &[(&str, &str, Option<&str>)] = &[
        (
            "2026-08-31-published-build-parity-check",
            "> **Area:** `published-parity` (work-unit `metadata.area`; added 2026-09-22 by plan `2026-09-20-published-runner-parity-count-comes-from-a-run-not-from-reports` Phase 3).",
            Some("published-parity"),
        ),
        (
            "2026-09-14-a-poison-ci-runner-takes-every-job-and-no-detector-sees-it",
            "> **Area:** `ci-runners` (work-unit `metadata.area`, exactly that key).",
            Some("ci-runners"),
        ),
        (
            "2026-09-15-two-closeout-scripts-fail-silently-on-a-windows-box",
            "> History: **Status: DRAFT 2026-09-15.** Authored at closeout by session `ff515a63` (spaceship) under `planning-and-scope` `finish-to-zero-includes-the-defect-underneath` (v6), from three defects met in one `/implement-plan` run (one of them, the allocator's CRLF path, was already fixed by qontinui-claude-config#961 while this session ran — finding `914bc31a` — so it is recorded here as prior art, not as a phase) of `2026-09-14-a-poison-ci-runner-takes-every-job-and-no-detector-sees-it`. Evidence: coord finding `7f5da040` (fleet-infra) and finding `b4bb2273` (landed-since CRLF). Not vetted; not implemented. **Repo:** `qontinui/qontinui-claude-config` (`scripts/`). **Area:** `fleet-tooling`.",
            Some("fleet-tooling"),
        ),
        (
            "2026-09-19-coord-tests-fail-on-a-windows-crlf-checkout",
            "> **Repo:** `qontinui-coord`. **Area:** `coord-tests`. Line references are to",
            Some("coord-tests"),
        ),
        (
            "2026-09-20-the-published-product-works-without-knowing-a-development-environment-exists",
            "> **Area:** `published-parity`.",
            Some("published-parity"),
        ),
        (
            "2026-09-20-the-second-ratchet-domain-is-operations-and-its-cost-is-compared-to-the-first",
            "> Area: domain-cost-ledger",
            Some("domain-cost-ledger"),
        ),
        (
            "2026-09-22-a-fan-out-skill-rediscovers-the-worktree-cap-once-per-subagent",
            "> **Repo:** `qontinui/qontinui-claude-config` (`.claude/commands/`). **Area:** `fleet-tooling`.",
            Some("fleet-tooling"),
        ),
        (
            "2026-09-22-new-project-initiation-pr-f-doctor-step-and-funnel-telemetry",
            "> **Area:** `new-project-initiation` (work-unit `metadata.area`, exactly that key).",
            Some("new-project-initiation"),
        ),
        // The measured free-text forms: rejected, with the value named.
        (
            "2026-09-19-orphan-target-reaper-cannot-remove-a-nested-windows-junction",
            "> **Repo:** `qontinui-runner`. **Area:** `agent_worktree` orphan target reaper.",
            None,
        ),
        (
            "2026-09-19-runner-reclaim-cannot-unlink-a-symlink-on-linux",
            "> **Repo:** `qontinui-runner`. **Area:** `agent_worktree` reclaim. Line references are to",
            None,
        ),
        (
            "2026-09-21-rejunction-on-linux-reports-success-without-creating-a-link",
            "> **Repo:** `qontinui-runner`. **Area:** `agent_worktree` reclaim, the `Rejunction` action.",
            None,
        ),
    ];

    #[test]
    fn status_block_area_fixtures_from_the_corpus() {
        for (stem, line, want) in STATUS_BLOCK_AREA_FIXTURES {
            let body = format!(
                "# {stem}\n\n> **Status: DRAFT 2026-09-22.** Summary.\n>\n{line}\n\nBody.\n"
            );
            let path = format!("plans/{stem}.md");
            let u = parse_work_unit(stem, &path, &body, &conv());
            assert_eq!(u.area.as_deref(), *want, "{stem}");
            let decl = extract_area(&body);
            assert_eq!(
                u.area_rejected,
                want.is_none()
                    .then(|| HeaderRejection::NotKebab("agent_worktree".to_string())),
                "{stem}: the rejection rides on the parsed unit for the reconcile to warn"
            );
            match want {
                Some(a) => assert_eq!(decl, HeaderDecl::Accepted(a.to_string()), "{stem}"),
                None => assert_eq!(
                    decl,
                    rej("agent_worktree".to_string()),
                    "{stem}: rejected, and the warning names the value"
                ),
            }
        }
    }

    /// The parity plan's own head, verbatim: its `**Repo(s):**` line mentions
    /// "scanner `Area:` parse" INSIDE the status block and BEFORE the real key.
    /// That inline-code mention is not a key (a backtick precedes it), so the
    /// declaration two lines on wins.
    #[test]
    fn inline_code_area_mention_is_not_a_key() {
        let body = "# The published-runner parity count comes from a run, not from reports\n\
\n\
> **Status: IN PROGRESS 2026-09-22.** Implementation started by session\n\
> Depends-On: 2026-08-31-published-build-parity-check\n\
>\n\
> **Repo(s):** `qontinui-runner` (harness, workflow, scanner `Area:` parse, sweep),\n\
> `qontinui-claude-config` (`/create-plan` header convention, knowledge-base page,\n\
> capability-doctor cross-link), `qontinui-dev-notes` (plan stamps only). No\n\
> `qontinui-coord` or `qontinui-web` change; no `coord.*` schema change.\n\
> **Area:** `published-parity` (work-unit `metadata.area`, exactly that key — and see\n\
> Phase 3: today this line reaches no work unit).\n\
";
        assert_eq!(
            extract_area(body),
            HeaderDecl::Accepted("published-parity".to_string())
        );
        assert_eq!(parse(body).area.as_deref(), Some("published-parity"));
    }

    /// `2026-09-02-coord-train-activity-idle-unserved-fires-on-a-moving-train`,
    /// verbatim: its `**Area:**` line sits OUTSIDE the status blockquote (after
    /// the blank line that ends it). Not read, and — being `Absent`, not
    /// `Rejected` — not warned either.
    #[test]
    fn area_outside_the_status_block_is_absent_not_rejected() {
        let body = "# coord's merge-status classifier calls a served PR \"orchestrator stalled\"\n\
\n\
> **Status: IN PROGRESS 2026-09-02.** Implementation started by session\n\
> **inherits** this defect rather than fixing it — see \"Interaction with\n\
> in-flight work\" below.\n\
\n\
**Repo:** `qontinui-coord`\n\
**Area:** `coord-merge-train`\n\
**Slug:** `2026-09-02-coord-train-activity-idle-unserved-fires-on-a-moving-train`\n\
";
        assert_eq!(extract_area(body), HeaderDecl::Absent);
        assert_eq!(parse(body).area, None);
        assert_eq!(parse(body).area_rejected, None, "Absent is never warned");
    }

    #[test]
    fn no_status_block_and_no_area_are_absent() {
        assert_eq!(extract_area("# T\n\n**Area:** `x`\n"), HeaderDecl::Absent);
        assert_eq!(
            extract_area("# T\n\n> **Status: DRAFT.** no area here\n"),
            HeaderDecl::Absent
        );
    }

    /// Key boundaries: `Sub-Area:` is not a key, and the FIRST real key decides
    /// even when a later one would have been valid — a malformed declaration is
    /// reported, not shadowed.
    #[test]
    fn area_key_boundary_and_first_key_decides() {
        let body = "> **Status: DRAFT.** Sub-Area: nope\n> **Area:** `ok-area`\n";
        assert_eq!(
            extract_area(body),
            HeaderDecl::Accepted("ok-area".to_string())
        );
        let body = "> **Status: DRAFT.**\n> Area: Bad_Area\n> **Area:** `ok-area`\n";
        assert_eq!(extract_area(body), rej("Bad_Area".to_string()));
    }

    /// Value delimiting: a backticked value ends at the closing backtick; an
    /// unclosed one takes the rest of the line (and fails); a bare value is the
    /// first whitespace token with trailing punctuation removed; an empty value
    /// is rejected as `""`.
    #[test]
    fn area_value_delimiting() {
        let one = |line: &str| extract_area(&format!("> **Status: DRAFT.**\n{line}\n"));
        assert_eq!(
            one("> **Area:** `a-b` (and more prose)"),
            HeaderDecl::Accepted("a-b".to_string())
        );
        assert_eq!(
            one("> **Area:** `a-b and more"),
            rej("a-b and more".to_string())
        );
        assert_eq!(
            one("> Area: a-b, then prose"),
            HeaderDecl::Accepted("a-b".to_string())
        );
        assert_eq!(
            one("> **Area: a-b.**"),
            HeaderDecl::Accepted("a-b".to_string())
        );
        assert_eq!(one("> **Area:**"), rej(String::new()));
    }

    /// Review round 1, item 2: mid-line prose `Area:` on the status line must
    /// not shadow the real bolded key on the next line.
    #[test]
    fn prose_area_on_the_status_line_does_not_shadow_the_bold_key() {
        let body =
            "> **Status: DRAFT.** Covers the grey Area: see below.\n> **Area:** `fleet-tooling`\n";
        assert_eq!(
            extract_area(body),
            HeaderDecl::Accepted("fleet-tooling".to_string())
        );
        // ...and an unbolded key that is NOT the first token is not a key.
        let body = "> **Status: DRAFT.**\n> See Area: nope\n";
        assert_eq!(extract_area(body), HeaderDecl::Absent);
    }

    /// The bolded key is accepted anywhere on the line — including glued to
    /// preceding punctuation, with no whitespace boundary.
    #[test]
    fn bold_key_needs_no_boundary() {
        let body = "> **Status: DRAFT.**\n> **Repo:** `qontinui-runner`.**Area:** fleet-tooling\n";
        assert_eq!(
            extract_area(body),
            HeaderDecl::Accepted("fleet-tooling".to_string())
        );
    }

    /// Recognised near-miss spellings are rejected with the spelling named —
    /// never silently absent — and their value is not read.
    #[test]
    fn near_miss_key_spellings_are_rejected_not_absent() {
        for (line, spelling) in [
            ("> **Area**: fleet-tooling", "**Area**:"),
            ("> *Area:* fleet-tooling", "*Area:*"),
            ("> **Repo:** x. *Area:* `fleet-tooling`", "*Area:*"),
        ] {
            let body = format!("> **Status: DRAFT.**\n{line}\n");
            assert_eq!(
                extract_area(&body),
                HeaderDecl::Rejected(HeaderRejection::Misspelled(spelling)),
                "{line:?}"
            );
            let u = parse(&body);
            assert_eq!(u.area, None);
            assert_eq!(u.area_rejected, Some(HeaderRejection::Misspelled(spelling)));
            assert!(
                HeaderRejection::Misspelled(spelling)
                    .to_string()
                    .contains(spelling),
                "the warning text names the spelling"
            );
        }
    }

    /// A bolded VALUE loses its opener as well as its closer.
    #[test]
    fn bolded_value_is_unwrapped() {
        let body = "> **Status: DRAFT.**\n> **Area:** **fleet-tooling**\n";
        assert_eq!(
            extract_area(body),
            HeaderDecl::Accepted("fleet-tooling".to_string())
        );
    }

    /// A CRLF checkout reads the same as LF: `str::lines()` strips the `\r\n`
    /// pair, so the parser never sees a `\r`, and the blank `\r\n` line still
    /// ends the blockquote.
    #[test]
    fn crlf_body_resolves_like_lf() {
        let body =
            "# T\r\n\r\n> **Status: DRAFT.** Summary.\r\n> **Area:** `ci-runners`\r\n\r\nBody.\r\n";
        assert_eq!(
            extract_area(body),
            HeaderDecl::Accepted("ci-runners".to_string())
        );
        let body = "# T\r\n\r\n> **Status: DRAFT.**\r\n> Area: domain-cost-ledger\r\n";
        assert_eq!(
            extract_area(body),
            HeaderDecl::Accepted("domain-cost-ledger".to_string())
        );
        let body = "# T\r\n\r\n> **Status: DRAFT.**\r\n\r\n> **Area:** `ci-runners`\r\n";
        assert_eq!(extract_area(body), HeaderDecl::Absent);
    }

    /// The template's `> **Repo(s):**` shape: a SECOND blockquote after a blank
    /// line is outside the status block, so an `**Area:**` there is Absent and
    /// unwarned.
    #[test]
    fn area_in_a_second_blockquote_is_absent() {
        let body = "# T\n\n> **Status: DRAFT.** Summary.\n\n> **Repo(s):** x\n> **Area:** `fleet-tooling`\n";
        assert_eq!(extract_area(body), HeaderDecl::Absent);
        assert_eq!(parse(body).area_rejected, None);
    }

    // --- initiative item -------------------------------------------------------
    //
    // `Initiative-Item:` shares `Area:`'s scanner (`key_on_line` over a
    // `KebabHeader`), so these mirror the area tests rather than re-proving
    // every delimiting rule: present in each accepted spelling, absent,
    // malformed, near-miss, and ignored outside the status block.

    #[test]
    fn extract_initiative_item_applies_the_kebab_fixtures() {
        for ok in KEBAB_ACCEPTED {
            for line in [
                format!("> **Initiative-Item:** `{ok}`"),
                format!("> Initiative-Item: {ok}"),
                format!("> **Initiative-Item:** {ok}."),
                format!("> **Initiative-Item: {ok}.**"),
            ] {
                let body = format!("# T\n\n> **Status: DRAFT.**\n{line}\n");
                assert_eq!(
                    extract_initiative_item(&body),
                    HeaderDecl::Accepted(ok.to_string()),
                    "{line:?}"
                );
            }
        }
        for bad in ["a--b", "a-", "-a", "A", "one_screen", "One-Screen"] {
            let body = format!("# T\n\n> **Status: DRAFT.**\n> **Initiative-Item:** `{bad}`\n");
            assert_eq!(extract_initiative_item(&body), rej(bad), "{bad:?}");
        }
    }

    /// The parsed unit carries an accepted item, and a malformed one rides on
    /// `initiative_item_rejected` for the reconcile to warn — the value named,
    /// never normalised into shape.
    #[test]
    fn initiative_item_present_and_malformed_on_the_parsed_unit() {
        let u = parse(
            "# T\n\n> **Status: DRAFT.**\n> **Initiative-Item:** `one-screen-project-state`\n",
        );
        assert_eq!(
            u.initiative_item.as_deref(),
            Some("one-screen-project-state")
        );
        assert_eq!(u.initiative_item_rejected, None);

        let u = parse("# T\n\n> **Status: DRAFT.**\n> Initiative-Item: One Screen\n");
        assert_eq!(u.initiative_item, None);
        assert_eq!(
            u.initiative_item_rejected,
            Some(HeaderRejection::NotKebab("One".to_string()))
        );
        let u = parse("# T\n\n> **Status: DRAFT.**\n> **Initiative-Item:**\n");
        assert_eq!(
            u.initiative_item_rejected,
            Some(HeaderRejection::NotKebab(String::new()))
        );
    }

    /// Absent is `(None, None)` — nothing pushed, nothing warned — whether the
    /// plan has no key at all, no status block, or the key only OUTSIDE the
    /// status blockquote (after the blank line, or in a second blockquote).
    #[test]
    fn initiative_item_absent_and_outside_the_status_block() {
        for body in [
            "# T\n\n> **Status: DRAFT.** no item here\n",
            "# T\n\n**Initiative-Item:** `x`\n",
            "# T\n\n> **Status: DRAFT.**\n\n**Initiative-Item:** `one-screen`\n",
            "# T\n\n> **Status: DRAFT.** Summary.\n\n> **Repo(s):** x\n> **Initiative-Item:** `one-screen`\n",
        ] {
            assert_eq!(extract_initiative_item(body), HeaderDecl::Absent, "{body:?}");
            let u = parse(body);
            assert_eq!(u.initiative_item, None, "{body:?}");
            assert_eq!(u.initiative_item_rejected, None, "Absent is never warned");
        }
        // Mid-line prose is not a key; only the first token after `>` is.
        assert_eq!(
            extract_initiative_item("> **Status: DRAFT.**\n> See Initiative-Item: nope\n"),
            HeaderDecl::Absent
        );
    }

    /// Near-miss spellings are rejected with the spelling named, and the
    /// warning text tells the author the right key — `**Initiative-Item:**`,
    /// not `**Area:**`.
    #[test]
    fn initiative_item_near_miss_spellings_are_rejected_not_absent() {
        for (line, spelling) in [
            ("> **Initiative-Item**: one-screen", "**Initiative-Item**:"),
            ("> *Initiative-Item:* one-screen", "*Initiative-Item:*"),
        ] {
            let body = format!("> **Status: DRAFT.**\n{line}\n");
            assert_eq!(
                extract_initiative_item(&body),
                HeaderDecl::Rejected(HeaderRejection::Misspelled(spelling)),
                "{line:?}"
            );
            let msg = HeaderRejection::Misspelled(spelling).to_string();
            assert!(msg.contains(spelling), "{msg}");
            assert!(msg.contains("write `**Initiative-Item:**`"), "{msg}");
        }
        // The area message is unchanged by the generalisation.
        assert!(HeaderRejection::Misspelled("*Area:*")
            .to_string()
            .contains("write `**Area:**`"));
    }

    /// The two keys are independent: one line may carry both, each resolves to
    /// its own value, and neither key is mistaken for the other.
    #[test]
    fn area_and_initiative_item_resolve_independently() {
        let body = "> **Status: DRAFT.**\n> **Area:** `fleet-tooling`. **Initiative-Item:** `one-screen`\n";
        let u = parse(body);
        assert_eq!(u.area.as_deref(), Some("fleet-tooling"));
        assert_eq!(u.initiative_item.as_deref(), Some("one-screen"));

        let only_item = "> **Status: DRAFT.**\n> Initiative-Item: one-screen\n";
        assert_eq!(extract_area(only_item), HeaderDecl::Absent);
        let only_area = "> **Status: DRAFT.**\n> Area: fleet-tooling\n";
        assert_eq!(extract_initiative_item(only_area), HeaderDecl::Absent);
    }

    /// The `/create-plan` template this binary bundles must put its `**Area:**`
    /// line where the parser reads it. Extract the fenced plan template, fill
    /// the `<area>` placeholder with a kebab value, and resolve it — so a
    /// template edit that moves the line out of the status blockquote fails CI.
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn create_plan_template_area_line_is_read_by_the_parser() {
        let doc = include_str!("../fleet_commands/create-plan.md");
        let open = "```markdown\n# Plan: <Title>\n";
        let start = doc
            .find(open)
            .expect("create-plan.md carries the fenced plan template")
            + "```markdown\n".len();
        let len = doc[start..]
            .find("\n```\n")
            .expect("the plan template fence closes");
        let template = &doc[start..start + len];
        assert!(
            template.contains("<area>"),
            "the template carries the <area> placeholder"
        );
        let filled = template.replace("<area>", "published-parity");
        assert_eq!(
            extract_area(&filled),
            HeaderDecl::Accepted("published-parity".to_string())
        );
        // Unfilled, the placeholder is rejected (and so warned), not absent.
        assert_eq!(extract_area(template), rej("<area>"));
    }

    // --- golden-file tests over the real plans corpus ------------------------

    #[test]
    fn golden_p1_primitive_opaque_implemented_no_deps() {
        let body = include_str!("fixtures/2026-06-18-coord-generic-work-unit-primitive.md");
        let u = parse_work_unit(
            "2026-06-18-coord-generic-work-unit-primitive",
            "plans/2026-06-18-coord-generic-work-unit-primitive.md",
            body,
            &conv(),
        );
        assert_eq!(
            u.status, "implemented",
            "decoy 'Flip to SHIPPED' must not win"
        );
        assert!(u.depends_on.is_empty(), "foundation plan has no Depends-On");
        assert!(u.title.is_some());
    }

    #[test]
    fn golden_adapter_in_progress_with_dep_and_four_phases() {
        let body = include_str!("fixtures/2026-06-18-harness-markdown-to-workunit-adapter.md");
        let u = parse_work_unit(
            "2026-06-18-harness-markdown-to-workunit-adapter",
            "plans/2026-06-18-harness-markdown-to-workunit-adapter.md",
            body,
            &conv(),
        );
        assert_eq!(u.status, "in_progress");
        assert_eq!(
            u.depends_on,
            vec!["2026-06-18-coord-generic-work-unit-primitive".to_string()]
        );
        assert_eq!(u.phases.len(), 4, "phases: {:?}", u.phases);
        assert_eq!(u.phases.first().map(|p| p.index), Some(1));
        assert_eq!(u.phases.last().map(|p| p.index), Some(4));
        assert!(u.phases[0].name.contains("parser"));
        assert!(u.phases[3].name.contains("parity"));
    }

    #[test]
    fn golden_draft_vetted_in_progress_status_and_deps() {
        let cases: &[(&str, &str, &str, &[&str])] = &[
            (
                "fixtures/2026-06-18-coord-decommission-markdown-plan-ingest.md",
                include_str!("fixtures/2026-06-18-coord-decommission-markdown-plan-ingest.md"),
                "draft",
                &[],
            ),
            (
                "fixtures/2026-06-18-coord-orchestration-generalize-off-plans.md",
                include_str!("fixtures/2026-06-18-coord-orchestration-generalize-off-plans.md"),
                "vetted",
                &["2026-06-18-coord-generic-work-unit-primitive"],
            ),
            (
                "fixtures/2026-06-18-coord-merge-scheduler-db-test-harness.md",
                include_str!("fixtures/2026-06-18-coord-merge-scheduler-db-test-harness.md"),
                "in_progress",
                &["2026-06-17-coord-land-push-failure-wedge-and-terminal-classification"],
            ),
        ];
        for (path, body, want_status, want_deps) in cases {
            let u = parse_work_unit(&slug_from_filename(path), path, body, &conv());
            assert_eq!(&u.status, want_status, "status mismatch for {path}");
            let want: Vec<String> = want_deps.iter().map(|s| s.to_string()).collect();
            assert_eq!(u.depends_on, want, "deps mismatch for {path}");
        }
    }
}
