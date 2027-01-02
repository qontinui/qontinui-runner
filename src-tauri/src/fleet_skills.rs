//! The agent SKILLS this binary ships, and their provisioning into a spawned
//! session's working directory.
//!
//! Sibling of [`crate::fleet_commands`], which does the same job for
//! `.claude/commands/*.md`. `claude` discovers project skills from
//! `<cwd>/.claude/skills/<name>/SKILL.md`, and on a device with no
//! `qontinui-claude-config` checkout there is no such directory at all — so the
//! fleet skills (`coord-revive`, `preflight`, `pr-status`, …) are unresolvable
//! there. This module BUNDLES them into the runner binary and writes them into
//! the session cwd.
//!
//! ## Why a `Dir`, not a `&[(&str, &str)]` roster
//!
//! A command is one markdown file, so [`crate::fleet_commands::FLEET_COMMANDS`]
//! can be a flat `(name, body)` list. A skill is a DIRECTORY — a mandatory
//! `SKILL.md` plus any number of helper scripts (`coord-pr-label` ships two
//! `.sh` files). Flattening that into a hand-maintained roster would mean one
//! `include_str!` per file and a roster edit for every helper script added.
//! [`include_dir`] embeds the tree instead, so **adding a skill is adding a
//! directory under `src-tauri/src/fleet_skills/` and nothing else** — no Rust
//! edit at all. The same crate already backs `spec_api::storage::EMBEDDED_PAGES`.
//!
//! ## The files in `fleet_skills/` are a RENDER, not the source of truth
//!
//! They are ordinary files in this public repository, reviewed through a normal
//! pull request, with git history as the tamper record — and that is why the
//! tree is checked in rather than fetched. But the CONTENT originates
//! elsewhere: `qontinui-claude-config/.claude/skills/**` is the SOURCE humans
//! edit, and every runner-side commit in this class is explicitly a *carry*
//! (`01c04a58`, "carry the coord-revive credential-door change into the bundled
//! copy"). Edit a skill THERE and copy it forward; an edit made directly here
//! is drift the moment it lands, and it is drift the source side will overwrite.
//!
//! An earlier version of this paragraph called these files "the CANONICAL
//! sources", which told a contributor to do the opposite. The direction, the
//! evidence for it, and the publish-cycle backstop that now detects a divergence
//! are in `crate::fleet`, in the block above `qontinui_root()`.
//!
//! ## Executable bits — embedded only
//!
//! `include_dir` embeds CONTENTS, not permissions, and git only records one
//! mode bit. A helper script written out with the default mode is not
//! executable on Unix, so a skill that shells out to it fails at the point of
//! use rather than at provisioning. [`provision_fleet_skills_with`] therefore
//! sets mode `0o755` on every `.sh` it writes **from the embedded tree** (Unix
//! only — Windows has no executable bit and `bash script.sh` works regardless).
//!
//! A file that came from the account layer is written [`PROVISIONED_FILE_MODE`]
//! — `0o644`, **no executable bit for owner, group or other**. Scripts in this
//! corpus are invoked as `bash <path>/<script>.sh`, which needs no `+x`, and
//! keeping the bit off is what stops "account-supplied text written to disk"
//! from becoming "account-supplied program registered with the OS". The
//! embedded tree is exempt because it is reviewed source in THIS repository
//! rather than text a backend handed this device.
//!
//! ## Every written `SKILL.md` states its provenance
//!
//! Each skill's manifest is written with the same `qontinui-provenance:`
//! frontmatter key a provisioned command body carries (one implementation,
//! [`crate::provenance`]), naming
//! `canonical=qontinui-claude-config:.claude/skills/<name>/SKILL.md` and the
//! rung that supplied it. Only `SKILL.md` is stamped: a helper script has no
//! frontmatter, and a key line in a `.sh` is a syntax error. See
//! `write_provisioned_file`. Instead the skill's `SKILL.md` records the blob of
//! every helper written beside it (`helpers=`).
//!
//! It is written before the helpers, and while they change it also names the texts
//! they had (`replaced=`). So after a failed write, a pass that was cut short or
//! two passes at once, every text on disk is still known as the runner's.
//!
//! ## A skill of the user's own is kept whole
//!
//! An unmarked or edited `SKILL.md`, or a helper the runner is not known to have
//! written (`fleet_skill_helpers.rs`), makes the skill the user's: none of its
//! files is written, and git names it as not committed.
//!
//! ## The canonical rung sits between the account layer and this tree
//!
//! Per skill name the provisioner picks a [`SkillSource`]: an account skill
//! (served, else disk cache) when the account supplies one, else the skill as
//! `qontinui-claude-config@origin/main` holds it in the runner's mirror
//! ([`crate::canonical_corpus`]), else this embedded tree. A canonical skill's
//! helper modes come from git — `100755` lands `0o755`, anything else
//! [`PROVISIONED_FILE_MODE`] — instead of the embedded tree's `.sh` heuristic,
//! and its `SKILL.md` is stamped `source=canonical canonical_sha=<sha12>`.
//!
//! ## The account-override layer — it exists now
//!
//! This paragraph used to say skills had no fetch layer because "the
//! server-side surface for that does not exist". That stopped being true on
//! **2026-09-02**, when qontinui-web#1071 merged. The surface is
//! `GET {api_base}/api/v1/agent-text-units?kind=skill&invocable_only=true`
//! (with an index projection at `…/agent-text-units/index`), authenticated with
//! the user access token — the same credential [`crate::agent_commands`] uses.
//! A unit's `files` is a JSONB map of **relative path → text**, so a multi-file
//! skill (`SKILL.md` plus a helper `.sh`) is representable in one row, which is
//! the property a single-body `agent_commands` row could not express and the
//! reason no such layer existed before.
//!
//! So skills now resolve the same three rungs the commands do —
//! `fresh fetch → disk cache → embedded default`, in [`crate::agent_skills`]
//! (with the canonical rung slotted in above the embedded default at
//! provisioning time — see "The canonical rung" above) —
//! and this embedded tree is the **offline floor** rather than the only copy a
//! session can read. That is what ends the re-vendor treadmill: a drifted
//! bundle degrades a served device to stale-by-one-fetch instead of being the
//! only thing it can ever see. The floor still matters and still ships, and the
//! bodies must stay free of any one operator's absolute paths — see
//! [`tests::bundled_skills_have_no_operator_local_paths`].
//!
//! Plan `2026-08-20-fleet-served-agent-skills`, Phases 4 and 6.

use std::path::Path;

use include_dir::{include_dir, Dir};
use tracing::{info, warn};

use crate::agent_skills::{AgentSkillRegistry, ResolvedSkill};
use crate::capability_manifest::{self, CapabilityObservation, ProvisionReport};
use crate::fleet_agents::{Refreshed, CHANGED_DURING_PASS};
use crate::fleet_skill_helpers as helpers;

/// The embedded skill tree. Each immediate subdirectory is one skill, named by
/// the directory (`coord-revive/` -> the `coord-revive` skill) and required to
/// contain a `SKILL.md` — the file `claude` reads to discover it.
pub(crate) static FLEET_SKILLS: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/src/fleet_skills");

/// The filename `claude` requires in each skill directory.
pub(crate) const SKILL_MANIFEST: &str = "SKILL.md";

/// The mode a file from the ACCOUNT layer is given on Unix: owner-writable,
/// world readable, and **no executable bit anywhere**. See the module docs.
// Windows has no executable bit, so `permissions` gives none there and this
// constant is read only by the cross-platform test that pins its value.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) const PROVISIONED_FILE_MODE: u32 = 0o644;

/// The embedded defaults as the resolver's own [`ResolvedSkill`] shape — one
/// entry per immediate subdirectory of [`FLEET_SKILLS`], carrying every file
/// underneath it at its tree-relative path.
///
/// Only immediate SUBDIRECTORIES are skills, so a file sitting at the root of
/// `src/fleet_skills/` is not part of any bundle and is not provisioned;
/// [`tests::embedded_skills_mirror_the_include_dir_tree`] fails loudly if one
/// appears. Today's tree has none.
///
/// A file whose bytes are not UTF-8 is DROPPED with a warning rather than
/// guessed at: the served half of this corpus is a `files` map of
/// `path -> text`, so a non-text file has no representation in the layer this
/// floor has to be interchangeable with. Nothing in the shipped bundle is
/// non-UTF-8 — it is `.md`, `.sh` and `.py` text (the `.py` files are the
/// `command-scripts` helpers and a `lib/` reader) — and
/// [`tests::every_embedded_file_is_text`] is what keeps that true, so no file
/// count is pinned here to go stale.
pub(crate) fn embedded_skills() -> Vec<ResolvedSkill> {
    let mut out = Vec::new();
    for skill in FLEET_SKILLS.dirs() {
        let Some(name) = skill.path().file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let mut files = qontinui_types::agent_text_units::AgentTextUnitFiles::new();
        collect_text_files(skill, skill.path(), &mut files);
        if files.is_empty() {
            warn!("fleet_skills: embedded skill {name:?} carries no readable file — skipping it");
            continue;
        }
        out.push(ResolvedSkill {
            name: name.to_string(),
            files,
            source: crate::agent_skills::AgentSkillSource::Builtin,
        });
    }
    out
}

/// Every UTF-8 file under `dir`, keyed by its path RELATIVE to `root` — the key
/// space a `files` map uses, and the one the provisioner joins under
/// `.claude/skills/<name>/`.
fn collect_text_files(
    dir: &Dir<'_>,
    root: &Path,
    out: &mut qontinui_types::agent_text_units::AgentTextUnitFiles,
) {
    for file in dir.files() {
        let Ok(rel) = file.path().strip_prefix(root) else {
            continue;
        };
        // `include_dir` paths use the host separator; the `files` key space is
        // `/`-separated, and `validate_agent_text_unit_file_path` rejects a
        // backslash outright.
        let key = rel.to_string_lossy().replace('\\', "/");
        match file.contents_utf8() {
            Some(text) => {
                out.insert(key, text.to_string());
            }
            None => warn!(
                "fleet_skills: embedded file {} is not UTF-8 — skipping it (the served \
                 layer this floor mirrors carries text only)",
                file.path().display()
            ),
        }
    }
    for sub in dir.dirs() {
        collect_text_files(sub, root, out);
    }
}

/// Provision the RESOLVED agent skills into `<workdir>/.claude/skills/<name>/`
/// so a `claude` session spawned with `workdir` as its cwd can resolve them as
/// PROJECT-scoped skills — even on a device with no `qontinui-claude-config`
/// checkout.
///
/// The set written is [`crate::agent_skills::resolve_registry`]'s output: the
/// account's skills where it has any, the embedded defaults otherwise.
///
/// Fail-soft, mirroring
/// [`crate::fleet_commands::provision_fleet_commands_for_session`]: any IO error
/// is logged via `tracing::warn!` and swallowed, because a provisioning failure
/// must never abort an otherwise-launchable spawn (the session simply lacks the
/// skills, which is the state every session was in before this module existed).
/// Resolution is fail-soft too: a failed fetch, a rejected credential, a
/// malformed unit, or a broken cache each degrade one step and warn, never
/// propagate.
///
/// Idempotent: a skill this runner wrote is refreshed. A skill of the user's own,
/// or one they edited, is kept whole, and so is a destination that is tracked by
/// the enclosing git repository, or where the tracked-file probe could not answer
/// inside one (then a skill whose `SKILL.md` exists is kept whole); see
/// [`provision_fleet_skills_with`] and [`crate::provision_guard`]. **A tracked file outranks a served override**:
/// the account layer decides what this binary would write, not whether it may
/// replace a repository's committed content.
pub(crate) fn provision_fleet_skills_for_session(workdir: &str) {
    let registry = crate::agent_skills::resolve_registry();
    let skills_dir = Path::new(workdir).join(".claude").join("skills");

    // The registry's own row: WHICH of `resolve_registry`'s three arms answered.
    // Recorded before the write, because it is a fact about resolution rather
    // than about provisioning and holds even if every write below is skipped.
    let arm = registry.resolution_arm();
    crate::capability_manifest::record_observation(
        "agent_skills_registry",
        CapabilityObservation::new(capability_manifest::Rung::from(arm)).with_detail(format!(
            "AgentSkillSource::{} — {} account skill(s) over {} embedded default(s)",
            arm.as_str(),
            registry.override_count(),
            registry.builtin_count(),
        )),
    );

    let canonical = crate::canonical_corpus::latest();
    match provision_fleet_skills_with(
        &skills_dir,
        &registry,
        canonical.as_deref().map(|c| &c.skills),
        crate::canonical_corpus::local_mirror().as_ref(),
    ) {
        Ok(report) => crate::capability_manifest::record_provision(workdir, report),
        Err(e) => {
            // The destination directory itself could not be created, so no file
            // was even attempted. Fail-soft as before — the spawn continues —
            // but the degradation is now a ROW, not only a log line.
            warn!(
                "fleet_skills: failed to provision skills into {} \
                 (continuing spawn; the fleet skills may not resolve): {e}",
                skills_dir.display()
            );
            let mut report = ProvisionReport::new(
                "fleet_skills",
                registry.resolved_file_count(),
                capability_manifest::Rung::Unresolved,
            )
            .with_destination(skills_dir.display().to_string());
            report.skip(
                skills_dir.display().to_string(),
                capability_manifest::SkipReason::WriteFailed(e.to_string()),
            );
            crate::capability_manifest::record_provision(workdir, report);
        }
    }
}

/// Whether the skill `name` is in the fleet corpus this runner SERVES into
/// sessions: the embedded bundle. The canonical rung only refreshes the BODIES
/// of skills the bundle already names (`canonical_corpus::bundled_skill_names`,
/// `SkillSource::choose`), so the bundle alone decides which skills a session
/// receives — and therefore which skills this runner may advertise.
///
/// A NEW fleet skill does not reach the bundle automatically:
/// `scripts/fleet-bundle-sync.sh` in qontinui-claude-config only carries files
/// the runner already bundles. Adding one is its own runner PR that vendors the
/// skill directory byte-identical to qontinui-claude-config's copy (plan
/// `2026-10-13-coord-expedited-land-lever-for-agents`, Phase 6).
///
/// NOT consulted: the account layer (`agent_skills` overrides), whose read is a
/// network fetch — an account-supplied skill of this name is served but not
/// advertised. That under-advertises (coord counts the review `unreviewed`),
/// never over-advertises. Cheap — a directory lookup in the binary — because
/// the heartbeat calls it every tick.
pub(crate) fn skill_is_served(name: &str) -> bool {
    FLEET_SKILLS.get_dir(name).is_some()
}

/// Number of embedded SKILLS — immediate subdirectories of [`FLEET_SKILLS`],
/// one per skill.
pub(crate) fn embedded_skill_count() -> usize {
    FLEET_SKILLS.dirs().count()
}

/// Number of embedded FILES across every skill directory.
///
/// **Not the same number as [`embedded_skill_count`], and the difference is why
/// this function exists.** A skill is a directory: a mandatory `SKILL.md` plus
/// any helper scripts, so the bundle is more files than skills — and a report
/// measured in skills-embedded against files-written is a category error that
/// reads as a permanent shortfall.
///
/// Test-only now: the provisioner's roster is the RESOLVED file count
/// ([`AgentSkillRegistry::resolved_file_count`]), which differs from this the
/// moment an account skill replaces or adds one. What this still pins is that
/// [`embedded_skills`] carries every file the `include_dir!` tree holds.
#[cfg(test)]
fn embedded_skill_file_count() -> usize {
    fn count(dir: &Dir<'_>) -> usize {
        dir.files().count() + dir.dirs().map(count).sum::<usize>()
    }
    count(&FLEET_SKILLS)
}

/// Where one skill's files come from for this pass, chosen per skill name by
/// the resolution precedence: account layer → canonical → embedded.
#[derive(Debug, Clone, Copy)]
enum SkillSource<'a> {
    /// The registry's entry: an account skill, or the embedded default when
    /// the canonical rung has no usable copy of it.
    Resolved(&'a ResolvedSkill),
    /// The skill as `qontinui-claude-config` holds it at `snapshot`.
    Canonical {
        skill: &'a crate::canonical_corpus::CanonicalSkill,
        snapshot: &'a crate::canonical_corpus::CanonicalSnapshot,
    },
}

impl<'a> SkillSource<'a> {
    /// Pick the source for `skill`: an account skill always stands; an
    /// embedded default is replaced by the canonical copy when there is one.
    fn choose(
        skill: &'a ResolvedSkill,
        canonical: Option<&'a crate::canonical_corpus::CanonicalSkills>,
    ) -> Self {
        if skill.source.is_account_supplied() {
            return SkillSource::Resolved(skill);
        }
        match canonical.and_then(|c| c.skills.get(&skill.name).map(|s| (s, &c.snapshot))) {
            Some((skill, snapshot)) => SkillSource::Canonical { skill, snapshot },
            None => SkillSource::Resolved(skill),
        }
    }

    fn files(&self) -> &'a qontinui_types::agent_text_units::AgentTextUnitFiles {
        match self {
            SkillSource::Resolved(s) => &s.files,
            SkillSource::Canonical { skill, .. } => &skill.files,
        }
    }

    /// The `source=` wire string stamped into `SKILL.md`.
    fn stamp_source(&self) -> &'static str {
        match self {
            SkillSource::Resolved(s) => s.source.as_str(),
            SkillSource::Canonical { .. } => "canonical",
        }
    }

    /// The `canonical_sha=` stamped into `SKILL.md`, canonical only.
    fn canonical_sha(&self) -> Option<&'a str> {
        match self {
            SkillSource::Resolved(_) => None,
            SkillSource::Canonical { snapshot, .. } => Some(snapshot.short()),
        }
    }

    /// The Unix mode `rel_path` is written with. Embedded: `0o755` for a
    /// `.sh` (the tree carries no permissions, so the extension is all there
    /// is). Account layer: never executable. Canonical: exactly what git
    /// recorded.
    fn mode(&self, rel_path: &str) -> u32 {
        match self {
            SkillSource::Resolved(s) => {
                let is_script =
                    Path::new(rel_path).extension().and_then(|e| e.to_str()) == Some("sh");
                if is_script && !s.source.is_account_supplied() {
                    0o755
                } else {
                    PROVISIONED_FILE_MODE
                }
            }
            SkillSource::Canonical { skill, .. } => {
                if skill.is_executable(rel_path) {
                    0o755
                } else {
                    PROVISIONED_FILE_MODE
                }
            }
        }
    }
}

/// Core of [`provision_fleet_skills_for_session`]: create `skills_dir` and write
/// every resolved skill under `<skills_dir>/<name>/`, returning the counts.
/// Split out so a unit test can drive it against a tempdir, mirroring
/// `fleet_commands::provision_fleet_commands_into`.
///
/// Idempotent (a second pass refreshes what the first wrote), with TWO
/// exceptions, each logged at `info!` and counted in
/// [`ProvisionReport::skipped`] WITH its reason. A skill that is the user's own,
/// or that they edited, is kept whole. And a destination that already exists AND
/// is tracked in the enclosing git repository is skipped: where the spawn cwd is a
/// checkout that tracks the destination path, an unconditional write silently
/// replaces the repo's own content and dirties its tree — and that outranks the
/// account layer: a served override never buys the right to overwrite committed
/// content.
///
/// Overwrite-idempotent, and deliberately **not** a mirror: a file that exists
/// on disk but is absent from the resolved bundle is left alone. Deleting a
/// subtree of a session's `.claude/skills/` on the strength of a remote list is
/// a much larger hazard than a stale sibling file, and the resolution chain
/// already replaces a skill's WHOLE bundle rather than merging into it.
///
/// **Every name and relative path is re-validated here** even though
/// [`crate::agent_skills::validate_override`] already did: this function takes
/// any registry, so the traversal refusal has to hold at the layer that
/// actually joins the path. A skill with a bad name, any bad path, or a key
/// that is another key's directory prefix is skipped ENTIRELY rather than
/// partially written — a half-written skill is a skill whose `SKILL.md` cites
/// files that are not there.
///
/// Two rules it deliberately does NOT re-check, because only the resolver can:
/// `is_invocable` and `SKILL.md` presence. A served unit passed both in
/// [`crate::agent_skills::validate_override`]; the embedded floor does not go
/// through that function at all, so an embedded directory named `_foo` WOULD be
/// provisioned as an invocable project skill. That is caught at test time by
/// [`tests::embedded_skills_are_provisionable`], which runs the served
/// validator over the shipped bundle.
///
/// **A per-FILE failure is a skip, not an abort.** Only the creation of
/// `skills_dir` itself propagates; everything after it degrades the one file
/// and continues, so a single unwritable path cannot cost a session every skill
/// that sorts after it.
///
/// **Fail-soft, and this is a hard requirement.** The tracked probe
/// ([`crate::provision_guard::TrackedPaths::probe`]) resolves EVERY failure — an
/// unreadable or absent git dir, no `git` binary, any non-zero exit, and a `git`
/// that hangs — to "nothing tracked", i.e. to writing exactly as before, with ONE
/// narrowing: when that failure happens inside a repository (a `.git` at or
/// above the dir), a skill whose `SKILL.md` already exists is kept WHOLE and every
/// other skill is written whole, helpers included (see that module's "UNKNOWN inside a
/// repository" section). A skipped write
/// must never become an aborted spawn, and a failed or slow probe must never
/// become one either. The probe runs ONCE for the whole tree, not
/// once per file, so this costs one process spawn rather than one per file.
/// `canonical` is the canonical rung's last loaded snapshot of the bundled
/// skills (`None` before the first refresh, or in a test); each skill's files
/// come from the [`SkillSource`] its name resolves to. `mirror` is where the
/// commit an older build's mark names is looked up (see
/// [`helpers::runners_helpers`]).
fn provision_fleet_skills_with(
    skills_dir: &Path,
    registry: &AgentSkillRegistry,
    canonical: Option<&crate::canonical_corpus::CanonicalSkills>,
    mirror: Option<&crate::canonical_corpus::Mirror>,
) -> std::io::Result<ProvisionReport> {
    use qontinui_types::agent_text_units::{
        validate_agent_text_unit_file_path, validate_agent_text_unit_name,
    };

    std::fs::create_dir_all(skills_dir)?;
    let resolved = registry.all();
    let sources: Vec<SkillSource<'_>> = resolved
        .iter()
        .map(|skill| SkillSource::choose(skill, canonical))
        .collect();
    // Versioned iff the repo tracks a file this pass would write for a BUILTIN
    // skill, never merely "anything under .claude/skills" — a repo-local skill
    // of the repo's own does not make it the bundle's source, and an
    // account-only skill is a path no commit of the repo will ever add, so it
    // is outside the roster the skip is confined to (provision_guard module doc).
    // The roster for a builtin is its EMBEDDED and CANONICAL file lists, never
    // the resolved source's: an account override's extra file is a path no
    // commit adds, and a sidecar the override drops is still one a commit can.
    // Before the first canonical refresh the roster is embedded-only, so a file
    // the vendoring repo added after this binary was built, which an override
    // happens to carry too, is written in that window — narrow, and stated.
    let mut roster: Vec<std::path::PathBuf> = Vec::new();
    for skill in &resolved {
        let Some(builtin) = registry.builtin(&skill.name) else {
            continue;
        };
        let mut rels: std::collections::BTreeSet<&String> = builtin.files.keys().collect();
        if let Some(c) = canonical.and_then(|c| c.skills.get(&skill.name)) {
            rels.extend(c.files.keys());
        }
        roster.extend(
            rels.into_iter()
                .map(|rel| Path::new(skill.dir_name()).join(rel)),
        );
    }
    let tracked = crate::provision_guard::TrackedPaths::probe(skills_dir).versioning(roster);
    let canonical_skills = sources
        .iter()
        .filter(|s| matches!(s, SkillSource::Canonical { .. }))
        .count();
    // The FILES are the embedded defaults unless an account skill replaced one;
    // the rung of the account layer itself is the separate
    // `agent_skills_registry` row, which the caller records. Same split as
    // `fleet_commands`.
    let mut out = ProvisionReport::new(
        "fleet_skills",
        sources.iter().map(|s| s.files().len()).sum(),
        capability_manifest::Rung::Embedded,
    )
    .with_destination(skills_dir.display().to_string())
    .with_detail(format!(
        "{} skill(s) resolved — {} embedded default(s), {} served from the canonical \
         mirror, {} account skill(s)",
        resolved.len(),
        registry.builtin_count(),
        canonical_skills,
        registry.override_count()
    ));

    // What this pass actually wrote, relative to `skills_dir`, so exactly
    // those skill directories (never a tracked path) are excluded from
    // `git status` after the loop.
    let mut written: Vec<std::path::PathBuf> = Vec::new();
    // The skills that are the user's own: their directory and each file in them
    // this pass would have written, relative to `skills_dir`.
    let mut kept: Vec<std::path::PathBuf> = Vec::new();
    let mut temp_files_hidden = false;
    for (skill, source) in resolved.iter().zip(&sources) {
        let files = source.files();
        // A whole-skill refusal is recorded as `<name>/*`, not as the bare
        // name: every OTHER entry in `skipped` is a file path, and a reader
        // grouping by `unit` must be able to tell "this skill" from "this file
        // of that skill".
        if let Err(e) = validate_agent_text_unit_name(&skill.name) {
            warn!(
                "fleet_skills: refusing to provision skill {:?} — {e}",
                skill.name
            );
            out.skip(
                format!("{}/*", skill.name),
                capability_manifest::SkipReason::Rejected(e.to_string()),
            );
            continue;
        }
        if let Some(bad) = files
            .keys()
            .find(|p| validate_agent_text_unit_file_path(p).is_err())
        {
            warn!(
                "fleet_skills: refusing to provision skill {:?} — file path {bad:?} is not a \
                 safe relative path",
                skill.name
            );
            out.skip(
                format!("{}/*", skill.name),
                capability_manifest::SkipReason::Rejected(format!(
                    "file path {bad:?} is not a safe relative path"
                )),
            );
            continue;
        }
        // Keys that are individually valid and JOINTLY unwritable — one key
        // that is another's directory prefix, or the same once case is folded.
        // `a` lands as a file and `create_dir_all("a")` then fails, mid-bundle,
        // with half the skill on disk. Refused as a whole rather than
        // discovered at the write.
        if let Some(why) = crate::agent_skills::unwritable_key_conflict(files) {
            warn!(
                "fleet_skills: refusing to provision skill {:?} — {why}",
                skill.name
            );
            out.skip(
                format!("{}/*", skill.name),
                capability_manifest::SkipReason::Rejected(why),
            );
            continue;
        }

        // UNKNOWN inside a repository: keep an existing skill WHOLE. Per-file
        // keeping would write only the files new in this build beside the old
        // ones and hand the session a skill that disagrees with itself (an old
        // SKILL.md naming helpers that changed). An absent skill is written.
        // Keyed on the skill's own SKILL.md, not the bare directory: an empty
        // or half-written directory (a parent created, then the write failed)
        // holds no skill a session could be using, so it is provisioned.
        if tracked.is_unknown_in_repo()
            && skills_dir
                .join(skill.dir_name())
                .join(SKILL_MANIFEST)
                .exists()
        {
            info!(
                "fleet_skills: keeping skill {:?} as it is on disk — {}",
                skill.name,
                capability_manifest::SkipReason::ProbeUnknownInRepo.describe()
            );
            out.skip(
                format!("{}/*", skill.name),
                capability_manifest::SkipReason::ProbeUnknownInRepo,
            );
            continue;
        }

        // The user's own skill of this name, or one they edited, stays WHOLE, for
        // the same reason as above. Its SKILL.md says whose it is, and a helper
        // says so for itself.
        let on_disk = match runners_copy(skills_dir, skill.dir_name(), files, &tracked, mirror) {
            Ok(on_disk) => on_disk,
            Err(reason) => {
                info!(
                    "fleet_skills: keeping skill {:?} - {}",
                    skill.name,
                    reason.describe()
                );
                let dir = Path::new(skill.dir_name());
                kept.push(dir.to_path_buf());
                kept.extend(files.keys().map(|rel| dir.join(rel)));
                out.skip(format!("{}/*", skill.name), reason);
                continue;
            }
        };

        let mut to_write: Vec<(&String, &String, std::path::PathBuf)> = Vec::new();
        for (rel_path, text) in files {
            // `include_dir` and the `files` map share one key space, relative to
            // the skills dir — which is exactly what `TrackedPaths` reports.
            let relative = Path::new(skill.dir_name()).join(rel_path);
            let dst = skills_dir.join(&relative);
            // Before `create_dir_all`: a skill whose every file is tracked must
            // not leave a new empty directory in the repository's working tree.
            // A per-file ProbeUnknownInRepo keep is dropped HERE: the whole-skill
            // decision above already chose to write this skill (its SKILL.md is
            // absent), and keeping some of its files would mix builds — exactly
            // what the whole-skill keep prevents. A GitTracked skip still holds.
            let reason = match tracked.skip_reason(&dst, &relative) {
                Some(capability_manifest::SkipReason::ProbeUnknownInRepo) => None,
                other => other,
            };
            if let Some(reason) = reason {
                info!(
                    "fleet_skills: skipping {} — {}; overwriting it could silently \
                     replace the enclosing repo's own content and dirty its tree",
                    dst.display(),
                    reason.describe()
                );
                out.skip(relative.display().to_string(), reason);
                continue;
            }
            to_write.push((rel_path, text, relative));
        }
        if to_write.is_empty() {
            continue;
        }
        if !temp_files_hidden {
            crate::provision_exclude::hide_temp_files("fleet_skills", skills_dir, &tracked);
            temp_files_hidden = true;
        }

        // SKILL.md goes first, so that its mark knows each text that can be on
        // disk from here on, whatever becomes of the writes that follow.
        to_write.sort_by_key(|(rel_path, ..)| *rel_path != SKILL_MANIFEST);
        let (blobs, replaced) = helper_blobs(
            &on_disk,
            to_write
                .iter()
                .filter(|(rel_path, ..)| *rel_path != SKILL_MANIFEST)
                .map(|(rel_path, text, _)| (*rel_path, *text)),
        );
        let mut manifest: Option<WrittenManifest<'_>> = None;
        let mut every_helper_written = true;
        for (rel_path, text, relative) in &to_write {
            let is_manifest = *rel_path == SKILL_MANIFEST;
            let stamped =
                is_manifest.then(|| stamped_manifest(&skill.name, text, source, &blobs, &replaced));
            let before = if is_manifest {
                on_disk.manifest.as_deref()
            } else {
                on_disk.helpers.get(*rel_path).map(Vec::as_slice)
            };
            let refreshed = write_provisioned_file(
                &skills_dir.join(relative),
                stamped.as_deref().unwrap_or(text),
                source.mode(rel_path),
                before,
                // Another pass that replaced the mark may not know this text.
                || manifest.as_ref().is_none_or(WrittenManifest::is_there),
            );
            // Per-FILE IO failures are skips, never `?`. Propagating here would
            // abandon every skill not yet reached — and `all()` puts the
            // embedded floor first, so one unwritable file would cost a session
            // most of its corpus. The failure is recorded against the file that
            // caused it rather than against the destination directory.
            let reason = match refreshed {
                Ok(Refreshed::Written) => {
                    out.record_written();
                    written.push(relative.clone());
                    if let Some(stamped) = stamped {
                        manifest = Some(WrittenManifest {
                            path: skills_dir.join(relative),
                            text,
                            stamped,
                        });
                    }
                    continue;
                }
                Ok(Refreshed::Changed) => capability_manifest::SkipReason::OperatorAuthored(
                    CHANGED_DURING_PASS.to_string(),
                ),
                Err(e) => capability_manifest::SkipReason::WriteFailed(e.to_string()),
            };
            warn!(
                "fleet_skills: did not write {} ({}) — continuing with the rest",
                relative.display(),
                reason.describe()
            );
            every_helper_written = false;
            // Without the new mark the helpers stay as they are too: the old skill
            // is whole, and nothing would say where a new helper came from.
            if is_manifest {
                let unit = if to_write.len() > 1 {
                    format!("{}/*", skill.name)
                } else {
                    relative.display().to_string()
                };
                out.skip(unit, reason);
                break;
            }
            out.skip(relative.display().to_string(), reason);
            // Another pass took the skill over, or the user did.
            if manifest.as_ref().is_some_and(|m| !m.is_there()) {
                break;
            }
        }

        // All written: no old text is left for the mark to name.
        if let Some(m) = manifest.filter(|_| every_helper_written && !replaced.is_empty()) {
            let done = write_provisioned_file(
                &m.path,
                &stamped_manifest(&skill.name, m.text, source, &blobs, &[]),
                source.mode(SKILL_MANIFEST),
                Some(m.stamped.as_bytes()),
                || true,
            );
            if let Err(e) = done {
                // Harmless: the mark knows more than it needs to, and the next pass
                // writes it again.
                warn!(
                    "fleet_skills: could not shorten the mark in {} ({e})",
                    m.path.display()
                );
            }
        }

        // One line hides the whole folder, so it must hold nothing of the user's: no
        // edit saved while this pass was writing, and no file they added. A folder
        // git tracks a part of gets a line per file instead.
        let dir = Path::new(skill.dir_name());
        if !tracked.tracks_any_under(dir) && !helpers::is_ours(skills_dir, dir, None) {
            written.retain(|path| !path.starts_with(dir));
            kept.push(dir.to_path_buf());
        }
    }

    // Keep what this pass wrote out of the checkout's `git status` (see
    // `crate::provision_exclude`). Best-effort: never fails the pass. A kept skill
    // loses the line an earlier pass wrote for it: it is the user's now, and git
    // must name it as not committed.
    crate::provision_exclude::exclude_written_paths(
        "fleet_skills",
        skills_dir,
        &written,
        &kept,
        &tracked,
        Some(helpers::OWNER),
    );

    if out.written == 0 {
        // Nothing landed at all — a stated outcome, not a claim that the
        // embedded floor delivered.
        out.set_rung(capability_manifest::Rung::Unresolved);
    }
    Ok(out)
}

/// The `SKILL.md` a pass wrote for a skill, whose mark vouches for the helpers the
/// pass writes after it.
struct WrittenManifest<'a> {
    path: std::path::PathBuf,
    /// The skill's own text, without the mark.
    text: &'a str,
    /// What was written: the text with its mark.
    stamped: String,
}

impl WrittenManifest<'_> {
    /// True while the file is still what the pass wrote.
    fn is_there(&self) -> bool {
        crate::fleet_agents::reads_as(&self.path, Some(self.stamped.as_bytes()))
    }
}

/// The blob of each helper as the mark is to name it, and the texts that may still
/// be there in their place: what is `on_disk` now, and what the old mark says
/// another pass was writing. `to_write` are the helpers this pass writes.
///
/// A helper the runner wrote and no longer ships stays in the mark for as long as
/// it is there, or an edit to it would go unnoticed in a folder git does not list.
fn helper_blobs<'a>(
    on_disk: &helpers::RunnersCopy,
    to_write: impl Iterator<Item = (&'a String, &'a String)>,
) -> (
    std::collections::BTreeMap<String, String>,
    Vec<(String, String)>,
) {
    use crate::provenance::git_blob_id;
    let mut blobs = std::collections::BTreeMap::new();
    let mut replaced = Vec::new();
    for (rel, text) in to_write {
        let new = git_blob_id(text.as_bytes());
        let now = on_disk.helpers.get(rel);
        if now.is_none_or(|bytes| bytes != text.as_bytes()) {
            let mut old: Vec<String> = on_disk.mark.as_ref().map_or_else(Vec::new, |mark| {
                mark.helper_blob(rel)
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            });
            old.extend(now.map(|bytes| git_blob_id(bytes)));
            old.dedup();
            old.retain(|blob| *blob != new);
            replaced.extend(old.into_iter().map(|blob| (rel.clone(), blob)));
        }
        blobs.insert(rel.clone(), new);
    }
    for (rel, bytes) in &on_disk.helpers {
        // On a file system that ignores case, a renamed helper is one file under
        // both names.
        if !blobs.keys().any(|name| name.eq_ignore_ascii_case(rel)) {
            blobs.insert(rel.clone(), git_blob_id(bytes));
        }
    }
    (blobs, replaced)
}

/// What is on disk of the skill `name`, or the reason why it belongs to the user
/// and must be kept whole. A file git tracks is not asked about: the pass skips it
/// anyway, and git can bring it back.
fn runners_copy(
    skills_dir: &Path,
    name: &str,
    files: &qontinui_types::agent_text_units::AgentTextUnitFiles,
    tracked: &crate::provision_guard::TrackedPaths,
    mirror: Option<&crate::canonical_corpus::Mirror>,
) -> Result<helpers::RunnersCopy, capability_manifest::SkipReason> {
    let relative = Path::new(name).join(SKILL_MANIFEST);
    let path = skills_dir.join(&relative);
    // Read before it is judged, so that the write can tell whether it still is
    // what was judged.
    let mut manifest = None;
    if !tracked.contains(&relative) {
        if let Some(why) = helpers::not_a_plain_file(skills_dir, &relative) {
            return Err(capability_manifest::SkipReason::OperatorAuthored(why));
        }
        manifest = std::fs::read(&path).ok();
        let shipped = files.get(SKILL_MANIFEST).map_or("", String::as_str);
        let canonical = crate::provenance::skill_canonical(name);
        if let Some(reason) = crate::fleet_commands::users_own(&path, &canonical, shipped) {
            return Err(reason);
        }
    }
    helpers::runners_helpers(skills_dir, name, files, tracked, mirror)
        .map(|found| helpers::RunnersCopy { manifest, ..found })
        .map_err(capability_manifest::SkipReason::OperatorAuthored)
}

/// [`provision_fleet_skills_with`] and no mirror: a test never reads the real one.
#[cfg(test)]
pub(crate) fn provision_fleet_skills_into(
    skills_dir: &Path,
    registry: &AgentSkillRegistry,
    canonical: Option<&crate::canonical_corpus::CanonicalSkills>,
) -> std::io::Result<ProvisionReport> {
    provision_fleet_skills_with(skills_dir, registry, canonical, None)
}

/// A skill's `SKILL.md` as it goes to disk, and only that file: through
/// [`crate::provenance`], so it carries the same `qontinui-provenance:`
/// frontmatter key every provisioned command body carries, with
/// `canonical=qontinui-claude-config:.claude/skills/<name>/SKILL.md` (plus
/// `canonical_sha=` when the canonical rung supplied it, and [`helper_blobs`]).
/// Every other file is written byte-for-byte: a helper script or a nested
/// reference file has no frontmatter to carry a key, and a key line in a `.sh` is
/// a syntax error. Those files' provenance is the ledger row
/// (`capability_manifest::ProvisionReport`) the pass records.
fn stamped_manifest(
    skill_name: &str,
    text: &str,
    source: &SkillSource<'_>,
    blobs: &std::collections::BTreeMap<String, String>,
    replaced: &[(String, String)],
) -> String {
    crate::provenance::with_provenance_and_helpers(
        &crate::provenance::skill_canonical(skill_name),
        text,
        source.stamp_source(),
        source.canonical_sha(),
        blobs,
        replaced,
    )
}

/// Create `path`'s parent and put `text` there, whole or not at all, with the mode
/// `mode`, provided that `before` is still what is there and `may_write` agrees.
///
/// One fallible unit so the caller can turn any of the failures into a single
/// per-file skip.
fn write_provisioned_file(
    path: &Path,
    text: &str,
    mode: u32,
    before: Option<&[u8]>,
    may_write: impl Fn() -> bool,
) -> std::io::Result<Refreshed> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Atomic: a helper cut short by a crash would read as the user's edit and keep
    // its skill as it is from then on.
    let permissions = permissions(mode);
    crate::fleet_agents::refresh_atomically(path, text.as_bytes(), permissions, before, may_write)
}

/// The provisioned file's Unix mode — see [`SkillSource::mode`] for which mode
/// each source gives a file, and the module docs for why an account file is never
/// executable.
#[cfg(unix)]
fn permissions(mode: u32) -> Option<std::fs::Permissions> {
    use std::os::unix::fs::PermissionsExt;
    Some(std::fs::Permissions::from_mode(mode))
}

/// Windows has no executable bit; `bash script.sh` runs regardless.
#[cfg(not(unix))]
fn permissions(_mode: u32) -> Option<std::fs::Permissions> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::agent_skills::tests::{bundle, skill_unit};
    use crate::agent_skills::{AgentSkillSource, ResolvedSkill};

    /// `skill_is_served` reads the real embedded bundle (plan
    /// 2026-10-13-coord-expedited-land-lever-for-agents Phase 3b).
    #[test]
    fn skill_is_served_reads_the_embedded_bundle() {
        assert!(skill_is_served("page-health"));
        assert!(!skill_is_served("no-such-skill-for-this-test"));
    }

    #[test]
    fn provisions_every_embedded_skill_into_dir() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");

        let out = provision_fleet_skills_into(&skills_dir, &AgentSkillRegistry::new(), None)
            .expect("provision");

        // Every embedded file lands, byte-identically to what `include_dir`
        // embedded, at the same relative path.
        let mut expected = 0usize;
        check_dir(&FLEET_SKILLS, &skills_dir, &mut expected);
        assert_eq!(
            out.written, expected,
            "written count should equal the embedded file count"
        );
        assert!(out.skipped.is_empty(), "nothing here is git-tracked");
        assert!(out.is_complete(), "a full pass must not read as degraded");
        assert_eq!(
            out.expected, expected,
            "the report's roster must be the embedded FILE count, not the skill count"
        );
        assert!(expected > 0, "the bundle should not be empty");
    }

    /// Every embedded file landed at its relative path. A skill's top-level
    /// `SKILL.md` carries the `qontinui-provenance:` key — stripping it with
    /// the ONE shared strip rule gives the embedded bytes back, and the key
    /// says `source=builtin` with the skill's canonical path. Every other file
    /// is byte-identical, and on Unix an embedded `.sh` keeps `0o755`.
    fn check_dir(dir: &Dir<'_>, dst_root: &std::path::Path, count: &mut usize) {
        for file in dir.files() {
            let dst = dst_root.join(file.path());
            assert!(dst.exists(), "{} should exist", dst.display());
            let on_disk = std::fs::read(&dst).expect("read provisioned file");
            let is_manifest = file.path().components().count() == 2
                && file.path().file_name().and_then(|n| n.to_str()) == Some(SKILL_MANIFEST);
            if is_manifest {
                let skill = file
                    .path()
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .expect("a manifest sits in a named skill dir");
                let text = String::from_utf8(on_disk).expect("SKILL.md is UTF-8");
                let (line, body) = crate::provenance::strip_provenance(&text)
                    .unwrap_or_else(|| panic!("{} carries no provenance key", dst.display()));
                assert_eq!(
                    body.as_bytes(),
                    file.contents(),
                    "{} minus its provenance key must be the embedded copy",
                    dst.display()
                );
                assert_eq!(line.source, "builtin");
                assert_eq!(line.canonical, crate::provenance::skill_canonical(skill));
                assert_eq!(line.runner_build, crate::provenance::RUNNER_BUILD);
                assert!(
                    crate::provenance::provenance_consistent(&text).is_ok(),
                    "{} must be self-consistent",
                    dst.display()
                );
            } else {
                assert_eq!(
                    on_disk,
                    file.contents(),
                    "{} should be byte-identical to the embedded copy",
                    dst.display()
                );
                #[cfg(unix)]
                if file.path().extension().and_then(|e| e.to_str()) == Some("sh") {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = std::fs::metadata(&dst).unwrap().permissions().mode();
                    assert_eq!(
                        mode & 0o777,
                        0o755,
                        "{} is an embedded script and must keep 0o755",
                        dst.display()
                    );
                }
            }
            *count += 1;
        }
        for sub in dir.dirs() {
            check_dir(sub, dst_root, count);
        }
    }

    /// A provisioned `SKILL.md`, read back with its provenance key removed.
    fn manifest_body(path: &std::path::Path) -> String {
        let text = std::fs::read_to_string(path).expect("read SKILL.md");
        crate::provenance::strip_provenance(&text)
            .unwrap_or_else(|| panic!("{} carries no provenance key", path.display()))
            .1
    }

    #[test]
    fn every_embedded_skill_has_a_manifest() {
        let mut skills = 0usize;
        for skill in FLEET_SKILLS.dirs() {
            skills += 1;
            let name = skill
                .path()
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("<unnamed>");
            assert!(
                skill.get_file(skill.path().join(SKILL_MANIFEST)).is_some(),
                "bundled skill {name} has no {SKILL_MANIFEST} — `claude` discovers a skill \
                 by that file, so a directory without one is provisioned but invisible; \
                 add src-tauri/src/fleet_skills/{name}/{SKILL_MANIFEST}"
            );
        }
        assert!(
            skills > 0,
            "no skills embedded — either the bundle lost its skills or the \
             include_dir! root went stale"
        );
    }

    /// A second pass refreshes what this runner wrote and keeps a skill whose
    /// SKILL.md somebody changed.
    #[test]
    fn a_second_pass_rewrites_its_own_skills_and_keeps_an_edited_one() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");

        let first = provision_fleet_skills_into(&skills_dir, &AgentSkillRegistry::new(), None)
            .expect("first provision");
        assert!(first.skipped.is_empty(), "nothing here is git-tracked");
        let again = provision_fleet_skills_into(&skills_dir, &AgentSkillRegistry::new(), None)
            .expect("second provision");
        assert_eq!((first.written, 0), (again.written, again.skipped.len()));

        let mine = skills_dir.join("coord-revive").join(SKILL_MANIFEST);
        std::fs::write(&mine, b"My own skill.\n").expect("write mine");
        let third = provision_fleet_skills_into(&skills_dir, &AgentSkillRegistry::new(), None)
            .expect("third provision");
        assert_eq!(third.skipped.len(), 1);
        assert_eq!(third.skipped[0].unit, "coord-revive/*");
        assert_eq!(std::fs::read(&mine).expect("read mine"), b"My own skill.\n");
    }

    /// UNKNOWN inside a repository (a linked-worktree `.git` FILE pointing at a
    /// gitdir that does not exist, so `git ls-files` fails): a skill whose
    /// `SKILL.md` already exists is kept WHOLE — none of its files is written, so a session can
    /// never get an old `SKILL.md` beside new helpers — while skills absent on
    /// disk are still provisioned. Plan
    /// `2026-10-04-shared-checkouts-pull-deterministically` Phase 2.
    #[test]
    fn an_unanswered_probe_inside_a_repo_keeps_an_existing_skill_whole() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        crate::provision_guard::test_support::assert_not_in_any_repo(tmp.path());
        std::fs::write(
            tmp.path().join(".git"),
            b"gitdir: /nonexistent/qontinui-fleet-skills-test\n",
        )
        .unwrap();
        let skills_dir = tmp.path().join(".claude").join("skills");
        let kept_dir = skills_dir.join("coord-revive");
        std::fs::create_dir_all(&kept_dir).unwrap();
        let manifest = kept_dir.join(SKILL_MANIFEST);
        std::fs::write(&manifest, b"# an older skill body\n").unwrap();

        let out = provision_fleet_skills_into(&skills_dir, &AgentSkillRegistry::new(), None)
            .expect("provision");

        assert!(
            out.skipped.iter().any(|s| s.unit == "coord-revive/*"
                && s.reason == crate::capability_manifest::SkipReason::ProbeUnknownInRepo),
            "the existing skill is kept whole, got {:?}",
            out.skipped
        );
        assert_eq!(
            std::fs::read_to_string(&manifest).unwrap(),
            "# an older skill body\n",
            "an existing skill file must not be overwritten when git could not be asked"
        );
        assert_eq!(
            std::fs::read_dir(&kept_dir).unwrap().count(),
            1,
            "no new file may be written into a kept skill"
        );
        assert!(out.written > 0, "absent skills are still provisioned");
    }

    /// The other half of the per-skill rule: with the probe UNKNOWN inside a
    /// repository, a skill directory holding a helper but NO `SKILL.md` is not
    /// kept — it is written whole, an older helper of the runner's refreshed, and
    /// no `ProbeUnknownInRepo` skip is recorded for it. A helper nobody knows
    /// keeps the skill, mark or no mark.
    #[test]
    fn an_unanswered_probe_inside_a_repo_writes_a_skill_without_a_manifest_whole() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        crate::provision_guard::test_support::assert_not_in_any_repo(tmp.path());
        std::fs::write(
            tmp.path().join(".git"),
            b"gitdir: /nonexistent/qontinui-fleet-skills-test\n",
        )
        .unwrap();
        let skills_dir = tmp.path().join(".claude").join("skills");
        let dir = skills_dir.join("pr-status");
        std::fs::create_dir_all(&dir).unwrap();
        let helper = dir.join("pr-status.sh");
        std::fs::write(&helper, V1_0_13_PR_STATUS_SH).unwrap();
        let unknown = skills_dir.join("coord-revive").join("coord-revive.sh");
        std::fs::create_dir_all(unknown.parent().unwrap()).unwrap();
        std::fs::write(&unknown, b"# whose is this?\n").unwrap();

        let out = provision_fleet_skills_into(&skills_dir, &AgentSkillRegistry::new(), None)
            .expect("provision");

        assert!(
            !out.skipped.iter().any(|s| s.unit.starts_with("pr-status")),
            "a skill with no SKILL.md is written whole, got {:?}",
            out.skipped
        );
        assert!(dir.join(SKILL_MANIFEST).exists(), "its SKILL.md is written");
        assert_ne!(
            std::fs::read_to_string(&helper).unwrap(),
            V1_0_13_PR_STATUS_SH,
            "the older helper is overwritten so the skill is one build"
        );
        assert!(kept_reason(&out, "coord-revive").contains("coord-revive.sh"));
        assert_eq!(std::fs::read(&unknown).unwrap(), b"# whose is this?\n");
        assert!(!unknown.with_file_name(SKILL_MANIFEST).exists());
    }

    /// A destination that is TRACKED by the enclosing git repository must be
    /// left alone: overwriting it would silently replace that repo's own
    /// content and dirty its tree. Same rule the sibling command provisioner
    /// enforces.
    #[test]
    fn a_git_tracked_destination_is_skipped_not_clobbered() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");
        std::fs::create_dir_all(skills_dir.join("coord-revive")).unwrap();
        crate::provision_guard::test_support::git_init(tmp.path());

        let tracked = skills_dir.join("coord-revive").join(SKILL_MANIFEST);
        std::fs::write(&tracked, b"# the repo's own skill\n").unwrap();
        crate::provision_guard::test_support::git_add(tmp.path(), &tracked);

        let out = provision_fleet_skills_into(&skills_dir, &AgentSkillRegistry::new(), None)
            .expect("provision");

        // The reason, not just the count — that pairing is the deliverable.
        let tracked_skips: Vec<_> = out
            .skipped
            .iter()
            .filter(|s| s.reason == crate::capability_manifest::SkipReason::GitTracked)
            .collect();
        assert_eq!(tracked_skips.len(), 1, "the tracked file should be skipped");
        assert!(
            tracked_skips[0].unit.ends_with(SKILL_MANIFEST),
            "the skipped unit must name the file, got {:?}",
            tracked_skips[0].unit
        );
        assert!(out.is_degraded(), "a skipped unit means the pass degraded");
        // The repo now VERSIONS `.claude/skills`, so every other embedded file
        // is absent and untracked there and is NOT created (plan
        // 2026-11-09-a-provisioned-copy-of-an-upstream-added-file-wedges-the-served-checkout-fast-forward
        // Phase 2) — including whole skill directories the repo never had.
        assert_eq!(out.written, 0);
        assert!(
            out.skipped
                .iter()
                .filter(|s| s.reason != crate::capability_manifest::SkipReason::GitTracked)
                .all(|s| s.reason == crate::capability_manifest::SkipReason::RootVersioned),
            "every other unit is skipped as root_versioned, got {:?}",
            out.skipped
        );
        assert_eq!(
            std::fs::read_to_string(&tracked).unwrap(),
            "# the repo's own skill\n",
            "a tracked destination must keep the repo's content, not the embedded copy"
        );
    }

    /// The untracked arm: same repo, same directory, but the file is not in the
    /// index. Git could not bring it back, so it is kept, and every other skill
    /// is still written.
    #[test]
    fn an_untracked_skill_of_the_users_own_is_kept() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");
        std::fs::create_dir_all(skills_dir.join("coord-revive")).unwrap();
        crate::provision_guard::test_support::git_init(tmp.path());

        let dst = skills_dir.join("coord-revive").join(SKILL_MANIFEST);
        std::fs::write(&dst, b"mine, not committed yet\n").unwrap();
        // Deliberately NOT `git add`ed.

        let out = provision_fleet_skills_into(&skills_dir, &AgentSkillRegistry::new(), None)
            .expect("provision");

        assert_eq!(std::fs::read(&dst).unwrap(), b"mine, not committed yet\n");
        assert_eq!(out.skipped.len(), 1, "got {:?}", out.skipped);
        assert!(out.written > 0);
    }

    // -- helper files, which carry no mark of their own ------------------------

    /// The skill `pr-status` as v1.0.13 bundled it
    /// (`git show v1.0.13:src-tauri/src/fleet_skills/pr-status/<file>`).
    const V1_0_13_PR_STATUS_MD: &str =
        include_str!("../tests/fixtures/fleet_skills_v1_0_13/pr-status.SKILL.md.txt");
    const V1_0_13_PR_STATUS_SH: &str =
        include_str!("../tests/fixtures/fleet_skills_v1_0_13/pr-status.pr-status.sh.txt");

    /// Why `out` kept the skill `name` whole as the user's own.
    fn kept_reason(out: &ProvisionReport, name: &str) -> String {
        let unit = format!("{name}/*");
        let skip = out.skipped.iter().find(|s| s.unit == unit);
        match skip.map(|s| &s.reason) {
            Some(capability_manifest::SkipReason::OperatorAuthored(why)) => why.clone(),
            _ => panic!("{name} was not kept as the user's: {:?}", out.skipped),
        }
    }

    /// Put `pr-status` on disk as v1.0.13 left it: its `SKILL.md` with the mark
    /// of that time, which names no helpers, and `helper` beside it.
    fn lay_down_v1_0_13(skills_dir: &Path, source: &str, sha: Option<&str>, helper: &str) {
        let dir = skills_dir.join("pr-status");
        std::fs::create_dir_all(&dir).unwrap();
        let canonical = crate::provenance::skill_canonical("pr-status");
        let manifest =
            crate::provenance::with_provenance(&canonical, V1_0_13_PR_STATUS_MD, source, sha);
        assert!(!manifest.contains("helpers="));
        std::fs::write(dir.join(SKILL_MANIFEST), manifest).unwrap();
        std::fs::write(dir.join("pr-status.sh"), helper).unwrap();
    }

    /// The embedded texts of `pr-status`: its `SKILL.md` and its helper.
    fn embedded_pr_status() -> (String, String) {
        let skills = embedded_skills();
        let skill = skills.iter().find(|s| s.name == "pr-status").unwrap();
        (
            skill.files[SKILL_MANIFEST].clone(),
            skill.files["pr-status.sh"].clone(),
        )
    }

    /// What `git status` says about untracked files, one line each.
    fn git_status(dir: &Path) -> String {
        let o = crate::process_helpers::no_window("git")
            .arg("-C")
            .arg(dir)
            .args(["status", "--porcelain", "--untracked-files=all"])
            .output()
            .expect("git status");
        String::from_utf8(o.stdout).unwrap()
    }

    /// A helper the user edited is theirs, and the skill stays as it is: a new
    /// `SKILL.md` beside an old helper would disagree with it. The runner told
    /// git to ignore the folder, so that line goes too.
    #[test]
    fn an_edited_helper_keeps_its_skill_whole_and_shows_in_git_status() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        crate::provision_guard::test_support::git_init(tmp.path());
        let skills_dir = tmp.path().join(".claude").join("skills");
        let registry = AgentSkillRegistry::new();
        provision_fleet_skills_into(&skills_dir, &registry, None).expect("first pass");

        let dir = skills_dir.join("pr-status");
        let marked = std::fs::read_to_string(dir.join(SKILL_MANIFEST)).unwrap();
        let mark = crate::provenance::provenance_consistent(&marked).expect("a mark");
        let (_, helper) = embedded_pr_status();
        assert_eq!(
            mark.helper_blob("pr-status.sh"),
            Some(crate::provenance::git_blob_id(helper.as_bytes()).as_str())
        );

        let mine = format!("{helper}# my own line\n");
        std::fs::write(dir.join("pr-status.sh"), &mine).expect("edit the helper");
        assert_eq!(git_status(tmp.path()), "", "the first pass's line hides it");
        let out = provision_fleet_skills_into(&skills_dir, &registry, None).expect("second pass");

        assert_eq!(out.skipped.len(), 1, "got {:?}", out.skipped);
        let why = kept_reason(&out, "pr-status");
        assert!(why.contains("pr-status.sh differs"), "{why}");
        assert_eq!(
            std::fs::read_to_string(dir.join("pr-status.sh")).unwrap(),
            mine
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(SKILL_MANIFEST)).unwrap(),
            marked
        );
        assert_eq!(
            git_status(tmp.path()),
            "?? .claude/skills/pr-status/SKILL.md\n?? .claude/skills/pr-status/pr-status.sh\n"
        );
    }

    /// An edited `SKILL.md` makes the skill the user's as well, and git shows it.
    #[test]
    fn a_kept_skill_shows_in_git_status() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        crate::provision_guard::test_support::git_init(tmp.path());
        let skills_dir = tmp.path().join(".claude").join("skills");
        let registry = AgentSkillRegistry::new();
        provision_fleet_skills_into(&skills_dir, &registry, None).expect("first pass");
        std::fs::write(
            skills_dir.join("preflight").join(SKILL_MANIFEST),
            "My own.\n",
        )
        .expect("write mine");
        provision_fleet_skills_into(&skills_dir, &registry, None).expect("second pass");
        assert_eq!(
            git_status(tmp.path()),
            "?? .claude/skills/preflight/SKILL.md\n"
        );
    }

    /// An untouched skill of v1.0.13 reaches this version's text, although its
    /// mark names no helpers and its helper has changed since: the list of texts
    /// the runner shipped knows it. Neither a mirror nor a commit is needed, and
    /// CRLF line ends are no edit.
    #[test]
    fn an_untouched_skill_of_v1_0_13_is_brought_to_this_versions_text() {
        let (manifest, helper) = embedded_pr_status();
        assert_ne!(helper, V1_0_13_PR_STATUS_SH, "the fixture proves nothing");
        for (source, sha, old) in [
            ("builtin", None, V1_0_13_PR_STATUS_SH.to_string()),
            (
                "canonical",
                Some("0123456789ab"),
                V1_0_13_PR_STATUS_SH.to_string(),
            ),
            ("builtin", None, V1_0_13_PR_STATUS_SH.replace('\n', "\r\n")),
        ] {
            let tmp = tempfile::tempdir().expect("create tempdir");
            let skills_dir = tmp.path().join(".claude").join("skills");
            lay_down_v1_0_13(&skills_dir, source, sha, &old);
            let out = provision_fleet_skills_into(&skills_dir, &AgentSkillRegistry::new(), None)
                .expect("provision");
            assert!(out.skipped.is_empty(), "{source}: {:?}", out.skipped);
            let dir = skills_dir.join("pr-status");
            assert_eq!(manifest_body(&dir.join(SKILL_MANIFEST)), manifest);
            assert_eq!(
                std::fs::read_to_string(dir.join("pr-status.sh")).unwrap(),
                helper
            );
        }
    }

    /// For a helper the list does not know, a `source=canonical` mark leads to
    /// the commit it names. Found there, the helper is the runner's; different
    /// there, it is the user's; and where the commit cannot be read nobody knows,
    /// so it is kept as well and the reason says so.
    #[test]
    fn a_canonical_mark_without_helper_hashes_is_checked_at_its_commit() {
        use crate::canonical_corpus::test_support::{mirror, remote_with};
        let never_bundled = "#!/bin/sh\necho served between two builds\n";
        let fixture = tempfile::tempdir().unwrap();
        let url = remote_with(
            fixture.path(),
            &[
                (".claude/skills/pr-status/SKILL.md", V1_0_13_PR_STATUS_MD),
                (".claude/skills/pr-status/pr-status.sh", never_bundled),
            ],
        );
        let held = mirror(fixture.path(), &url);
        let sha = held.refresh().expect("refresh").short().to_string();
        let edited = format!("{never_bundled}# mine\n");

        let run = |sha: &str, helper: &str, mirror| {
            let tmp = tempfile::tempdir().expect("create tempdir");
            let skills_dir = tmp.path().join(".claude").join("skills");
            lay_down_v1_0_13(&skills_dir, "canonical", Some(sha), helper);
            let registry = AgentSkillRegistry::new();
            let out =
                provision_fleet_skills_with(&skills_dir, &registry, None, mirror).expect("pass");
            let path = skills_dir.join("pr-status").join("pr-status.sh");
            (out, std::fs::read_to_string(path).unwrap())
        };

        let (out, now) = run(&sha, never_bundled, Some(&held));
        assert!(out.skipped.is_empty(), "got {:?}", out.skipped);
        assert_eq!(now, embedded_pr_status().1);

        let (out, now) = run(&sha, &edited, Some(&held));
        let why = kept_reason(&out, "pr-status");
        assert!(why.contains("pr-status.sh differs from"), "{why}");
        assert_eq!(now, edited);

        for (sha, mirror) in [("0123456789ab", Some(&held)), (sha.as_str(), None)] {
            let (out, now) = run(sha, never_bundled, mirror);
            let why = kept_reason(&out, "pr-status");
            assert!(
                why.contains("pr-status.sh has an origin that could not be read"),
                "{why}"
            );
            assert_eq!(now, never_bundled, "what cannot be checked is kept");
        }
    }

    /// The hashes in the mark are enough for a text that was never bundled: a
    /// served helper the user left alone follows the next version of it.
    #[test]
    fn a_marked_helper_that_was_never_bundled_is_refreshed() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");
        let pass = |helper: &str| {
            let registry = registry_with(vec![skill_unit(
                "pr-status",
                bundle(&[("SKILL.md", "# served\n"), ("lib/own tool.sh", helper)]),
            )]);
            provision_fleet_skills_into(&skills_dir, &registry, None).expect("provision")
        };
        let helper = skills_dir.join("pr-status").join("lib/own tool.sh");
        pass("echo 1\n");
        let out = pass("echo 2\n");
        assert!(out.skipped.is_empty(), "got {:?}", out.skipped);
        assert_eq!(std::fs::read_to_string(&helper).unwrap(), "echo 2\n");

        std::fs::write(&helper, "echo mine\n").unwrap();
        let out = pass("echo 3\n");
        assert!(kept_reason(&out, "pr-status").contains("lib/own tool.sh differs"));
        assert_eq!(std::fs::read_to_string(&helper).unwrap(), "echo mine\n");
    }

    /// A skill's files are replaced by a rename, so a crash leaves the old text or
    /// the new one and never a part of it, which would read as the user's edit. A
    /// hard link shows which it was: written in place, the other name would change
    /// too. Git lists no temporary file a crash left, not even in a kept skill.
    #[test]
    fn a_skill_file_is_replaced_whole_and_a_leftover_temp_file_is_hidden() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        crate::provision_guard::test_support::git_init(tmp.path());
        let skills_dir = tmp.path().join(".claude").join("skills");
        lay_down_v1_0_13(&skills_dir, "builtin", None, V1_0_13_PR_STATUS_SH);
        let dir = skills_dir.join("pr-status");
        let files = [SKILL_MANIFEST, "pr-status.sh"];
        let before = files.map(|f| {
            let other_name = tmp.path().join(".git").join(f);
            std::fs::hard_link(dir.join(f), &other_name).unwrap();
            (std::fs::read(&other_name).unwrap(), other_name)
        });
        for f in files {
            let temp = crate::fleet_agents::temp_file_beside(&dir.join(f)).unwrap();
            temp.keep().unwrap();
        }

        let registry = AgentSkillRegistry::new();
        let out = provision_fleet_skills_into(&skills_dir, &registry, None).expect("provision");
        assert!(out.skipped.is_empty(), "got {:?}", out.skipped);
        for (f, (old, other_name)) in files.iter().zip(&before) {
            assert_ne!(
                &std::fs::read(dir.join(f)).unwrap(),
                old,
                "{f} is refreshed"
            );
            assert_eq!(&std::fs::read(other_name).unwrap(), old, "{f} by a rename");
        }
        assert_eq!(git_status(tmp.path()), "");

        std::fs::write(dir.join("pr-status.sh"), "mine\n").unwrap();
        provision_fleet_skills_into(&skills_dir, &registry, None).expect("second pass");
        assert_eq!(
            git_status(tmp.path()),
            "?? .claude/skills/pr-status/SKILL.md\n?? .claude/skills/pr-status/pr-status.sh\n"
        );
    }

    /// A pass over `skills_dir` in which the account supplies `pr-status` with the
    /// helpers `files`, a text that was never bundled.
    fn served_pass(skills_dir: &Path, files: &[(&str, &str)]) -> ProvisionReport {
        let mut all = vec![("SKILL.md", "# served\n")];
        all.extend_from_slice(files);
        let mut registry = AgentSkillRegistry::from_embedded(&[]);
        let units = vec![skill_unit("pr-status", bundle(&all))];
        assert_eq!(registry.set_overrides(units, AgentSkillSource::Served), 1);
        provision_fleet_skills_into(skills_dir, &registry, None).expect("provision")
    }

    /// Whatever write a pass fails or is cut short at, the next version still
    /// knows each helper on disk as the runner's, and ends with the plain mark.
    #[test]
    fn a_pass_that_ends_early_leaves_no_helper_that_reads_as_the_users() {
        // The writes of a pass that changes two helpers: SKILL.md, both, SKILL.md.
        for works in 0..=4usize {
            for only_one_fails in [false, true] {
                let tmp = tempfile::tempdir().expect("create tempdir");
                let skills_dir = tmp.path().join(".claude").join("skills");
                let texts = |n: &'static str| [("a.sh", n), ("b.sh", n)];
                served_pass(&skills_dir, &texts("echo 1\n"));
                let mut seen = 0usize;
                crate::fleet_agents::test_support::before_each_rename(
                    move |_| {
                        seen += 1;
                        let fails = seen > works && (!only_one_fails || seen == works + 1);
                        if fails {
                            return Err(std::io::Error::other("injected"));
                        }
                        Ok(())
                    },
                    || served_pass(&skills_dir, &texts("echo 2\n")),
                );

                let out = served_pass(&skills_dir, &texts("echo 3\n"));
                let case = format!("{works} {only_one_fails}");
                assert!(out.skipped.is_empty(), "{case}: {:?}", out.skipped);
                let dir = skills_dir.join("pr-status");
                for helper in ["a.sh", "b.sh"] {
                    let now = std::fs::read_to_string(dir.join(helper)).unwrap();
                    assert_eq!(now, "echo 3\n", "{case}");
                }
                let manifest = std::fs::read_to_string(dir.join(SKILL_MANIFEST)).unwrap();
                assert!(!manifest.contains("replaced="), "{case}: {manifest}");
            }
        }
    }

    /// A second pass with other texts, or with the ones from before, running whole
    /// between two writes of the first one, leaves no helper that reads as the
    /// user's either.
    #[test]
    fn two_passes_at_once_leave_no_helper_that_reads_as_the_users() {
        for (at, others) in (1..=4usize).flat_map(|at| [(at, "echo 1\n"), (at, "echo 3\n")]) {
            let tmp = tempfile::tempdir().expect("create tempdir");
            let skills_dir = tmp.path().join(".claude").join("skills");
            let texts = |n: &'static str| [("a.sh", n), ("b.sh", n)];
            served_pass(&skills_dir, &texts("echo 1\n"));
            let (mut seen, other) = (0usize, skills_dir.clone());
            crate::fleet_agents::test_support::before_each_rename(
                move |_| {
                    seen += 1;
                    if seen == at {
                        served_pass(&other, &[("a.sh", others), ("b.sh", others)]);
                    }
                    Ok(())
                },
                || served_pass(&skills_dir, &texts("echo 2\n")),
            );

            let out = served_pass(&skills_dir, &texts("echo 4\n"));
            assert!(out.skipped.is_empty(), "{at} {others}: {:?}", out.skipped);
            for helper in ["a.sh", "b.sh"] {
                let now = std::fs::read_to_string(skills_dir.join("pr-status").join(helper));
                assert_eq!(now.unwrap(), "echo 4\n", "{at} {others}");
            }
        }
    }

    /// An edit of `SKILL.md` saved just before the pass shortens its mark stays,
    /// and git shows it.
    #[test]
    fn a_manifest_saved_at_the_last_write_is_kept_and_shows() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        crate::provision_guard::test_support::git_init(tmp.path());
        let skills_dir = tmp.path().join(".claude").join("skills");
        served_pass(&skills_dir, &[("a.sh", "echo 1\n")]);
        let mut manifest_writes = 0usize;
        crate::fleet_agents::test_support::before_each_rename(
            move |dst| {
                manifest_writes += usize::from(dst.ends_with(SKILL_MANIFEST));
                if manifest_writes == 2 {
                    std::fs::write(dst, "mine\n")?;
                }
                Ok(())
            },
            || served_pass(&skills_dir, &[("a.sh", "echo 2\n")]),
        );
        let manifest = skills_dir.join("pr-status").join(SKILL_MANIFEST);
        assert_eq!(std::fs::read_to_string(manifest).unwrap(), "mine\n");
        assert_eq!(
            git_status(tmp.path()),
            "?? .claude/skills/pr-status/SKILL.md\n?? .claude/skills/pr-status/a.sh\n"
        );
    }

    /// A file the user puts into a skill's folder shows in git, with helpers in the
    /// skill or without, and whichever worktree runs the next pass. The skill is
    /// still the runner's and follows the next version.
    #[test]
    fn a_file_added_to_a_skill_shows_in_git_status() {
        for (one, two) in [
            (vec![], vec![]),
            (vec![("a.sh", "echo 1\n")], vec![("a.sh", "echo 2\n")]),
        ] {
            let tmp = tempfile::tempdir().expect("create tempdir");
            let (main, linked) =
                crate::provision_exclude::test_support::linked_worktree(tmp.path());
            let [here, there] = [&main, &linked].map(|w| w.join(".claude").join("skills"));
            served_pass(&here, &one);
            served_pass(&there, &one);
            assert_eq!(git_status(&main) + &git_status(&linked), "");

            std::fs::write(here.join("pr-status").join("mine.md"), "mine\n").unwrap();
            for skills_dir in [&there, &here, &there] {
                let out = served_pass(skills_dir, &two);
                assert!(out.skipped.is_empty(), "got {:?}", out.skipped);
                let status = git_status(&main);
                assert!(status.contains("pr-status/mine.md"), "{status:?}");
            }
        }
    }

    /// With only `SKILL.md` gone nothing says where an unlisted helper came from, so
    /// it is kept, and the reason says how to get the skill back.
    #[test]
    fn a_skill_without_its_manifest_says_how_to_get_it_back() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");
        served_pass(&skills_dir, &[("a.sh", "echo 1\n")]);
        let dir = skills_dir.join("pr-status");
        std::fs::remove_file(dir.join(SKILL_MANIFEST)).unwrap();
        let why = kept_reason(
            &served_pass(&skills_dir, &[("a.sh", "echo 2\n")]),
            "pr-status",
        );
        let advice = format!("delete its whole folder {}", dir.display());
        assert!(why.contains(&advice), "{why}");
    }

    /// A helper the skill no longer has stays known for as long as it is there:
    /// untouched it is no reason to keep the skill, and edited it is one, also
    /// some passes later, and git shows it.
    #[test]
    fn an_edited_helper_that_is_no_longer_shipped_keeps_its_skill() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        crate::provision_guard::test_support::git_init(tmp.path());
        let skills_dir = tmp.path().join(".claude").join("skills");
        served_pass(
            &skills_dir,
            &[("a.sh", "echo 1\n"), ("lib/old one.sh", "old\n")],
        );
        for text in ["echo 2\n", "echo 3\n"] {
            let out = served_pass(&skills_dir, &[("a.sh", text)]);
            assert!(out.skipped.is_empty(), "got {:?}", out.skipped);
        }
        assert_eq!(git_status(tmp.path()), "");

        let dir = skills_dir.join("pr-status");
        std::fs::write(dir.join("lib/old one.sh"), "mine\n").unwrap();
        let out = served_pass(&skills_dir, &[("a.sh", "echo 4\n")]);
        assert!(kept_reason(&out, "pr-status").contains("lib/old one.sh differs"));
        assert_eq!(
            std::fs::read_to_string(dir.join("a.sh")).unwrap(),
            "echo 3\n"
        );
        assert!(git_status(tmp.path()).contains("old one.sh"));
    }

    /// A helper the user saves while the pass is running stays as they saved it,
    /// and git shows it.
    #[test]
    fn a_helper_saved_during_the_pass_is_kept() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        crate::provision_guard::test_support::git_init(tmp.path());
        let skills_dir = tmp.path().join(".claude").join("skills");
        lay_down_v1_0_13(&skills_dir, "builtin", None, V1_0_13_PR_STATUS_SH);
        let out = crate::fleet_agents::test_support::before_each_rename(
            |dst| {
                if dst.ends_with("pr-status/pr-status.sh") {
                    std::fs::write(dst, "mine\n")?;
                }
                Ok(())
            },
            || provision_fleet_skills_into(&skills_dir, &AgentSkillRegistry::new(), None),
        )
        .expect("provision");

        let helper = skills_dir.join("pr-status").join("pr-status.sh");
        assert_eq!(std::fs::read_to_string(helper).unwrap(), "mine\n");
        assert_eq!(out.skipped.len(), 1, "got {:?}", out.skipped);
        assert_eq!(
            git_status(tmp.path()),
            "?? .claude/skills/pr-status/SKILL.md\n?? .claude/skills/pr-status/pr-status.sh\n"
        );
    }

    /// Another skill's `SKILL.md` copied over this one is the user's choice, and
    /// CRLF line ends alone are not.
    #[test]
    fn a_manifest_is_kept_when_copied_and_refreshed_when_only_its_line_ends_changed() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");
        let registry = AgentSkillRegistry::new();
        lay_down_v1_0_13(&skills_dir, "builtin", None, V1_0_13_PR_STATUS_SH);
        let manifest = skills_dir.join("pr-status").join(SKILL_MANIFEST);
        let old = std::fs::read_to_string(&manifest).unwrap();
        std::fs::write(&manifest, old.replace('\n', "\r\n")).unwrap();
        let out = provision_fleet_skills_into(&skills_dir, &registry, None).expect("first pass");
        assert!(out.skipped.is_empty(), "got {:?}", out.skipped);
        assert_eq!(manifest_body(&manifest), embedded_pr_status().0);

        let other = skills_dir.join("preflight").join(SKILL_MANIFEST);
        std::fs::copy(&other, &manifest).unwrap();
        let out = provision_fleet_skills_into(&skills_dir, &registry, None).expect("second pass");
        assert!(kept_reason(&out, "pr-status").contains("is a copy of"));
        assert_eq!(
            std::fs::read(&manifest).unwrap(),
            std::fs::read(&other).unwrap()
        );
    }

    /// A skill that is no longer bundled gets no pass of its own, so the exclude
    /// update looks at its mark and at its helpers: untouched it stays hidden,
    /// edited it shows.
    #[test]
    fn an_edited_skill_that_is_no_longer_bundled_shows_in_git_status() {
        for (file, mine) in [(SKILL_MANIFEST, "No mark.\n"), ("run.sh", "mine\n")] {
            let tmp = tempfile::tempdir().expect("create tempdir");
            crate::provision_guard::test_support::git_init(tmp.path());
            let skills_dir = tmp.path().join(".claude").join("skills");
            let registry = registry_with(vec![skill_unit(
                "retired",
                bundle(&[("SKILL.md", "# retired\n"), ("run.sh", "echo 1\n")]),
            )]);
            provision_fleet_skills_into(&skills_dir, &registry, None).expect("first pass");
            let registry = AgentSkillRegistry::new();
            provision_fleet_skills_into(&skills_dir, &registry, None).expect("second pass");
            assert_eq!(git_status(tmp.path()), "", "an untouched one stays hidden");

            std::fs::write(skills_dir.join("retired").join(file), mine).unwrap();
            provision_fleet_skills_into(&skills_dir, &registry, None).expect("third pass");
            assert_eq!(
                git_status(tmp.path()),
                "?? .claude/skills/retired/SKILL.md\n?? .claude/skills/retired/run.sh\n",
                "{file}"
            );
        }
    }

    /// Linked worktrees share one exclude file: a skill whose helper the user
    /// edited in one of them stays visible there after a pass in another.
    #[test]
    fn a_skill_kept_in_another_worktree_stays_visible_there() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let (main, linked) = crate::provision_exclude::test_support::linked_worktree(tmp.path());
        let pass = |worktree: &Path| {
            let skills_dir = worktree.join(".claude").join("skills");
            provision_fleet_skills_into(&skills_dir, &AgentSkillRegistry::new(), None)
                .expect("a pass");
        };
        pass(&main);
        pass(&linked);
        assert_eq!(git_status(&main) + &git_status(&linked), "");

        let helper = main.join(".claude/skills/pr-status/pr-status.sh");
        std::fs::write(helper, "mine\n").unwrap();
        for worktree in [&linked, &main, &linked] {
            pass(worktree);
            assert_eq!(
                git_status(&main),
                "?? .claude/skills/pr-status/SKILL.md\n?? .claude/skills/pr-status/pr-status.sh\n"
            );
        }
    }

    /// The runner never writes through a link: neither a linked helper nor a
    /// linked skill folder.
    #[cfg(unix)]
    #[test]
    fn a_linked_helper_or_skill_folder_is_kept() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");
        let registry = AgentSkillRegistry::new();
        provision_fleet_skills_into(&skills_dir, &registry, None).expect("first pass");

        let mine = tmp.path().join("mine");
        std::fs::create_dir_all(&mine).unwrap();
        let (_, helper) = embedded_pr_status();
        std::fs::write(mine.join("tool.sh"), &helper).unwrap();
        let linked = skills_dir.join("pr-status").join("pr-status.sh");
        std::fs::remove_file(&linked).unwrap();
        std::os::unix::fs::symlink(mine.join("tool.sh"), &linked).unwrap();
        let folder = skills_dir.join("preflight");
        std::fs::remove_dir_all(&folder).unwrap();
        std::os::unix::fs::symlink(&mine, &folder).unwrap();

        let out = provision_fleet_skills_into(&skills_dir, &registry, None).expect("second pass");
        assert!(kept_reason(&out, "pr-status").contains("is not a regular file"));
        assert!(kept_reason(&out, "preflight").contains("is not a real directory"));
        assert!(!mine.join(SKILL_MANIFEST).exists());
    }

    /// A fresh checkout used as a session cwd must not read dirty after a
    /// provisioning pass: every skill directory written is excluded via the
    /// repo's `info/exclude`, and a second pass adds no duplicate lines.
    #[test]
    fn provisioned_skills_do_not_dirty_the_checkout() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        crate::provision_guard::test_support::git_init(tmp.path());
        let skills_dir = tmp.path().join(".claude").join("skills");
        let registry = AgentSkillRegistry::new();

        let out = provision_fleet_skills_into(&skills_dir, &registry, None).expect("provision");
        assert!(out.written > 0);
        let status = |dir: &Path| {
            let o = crate::process_helpers::no_window("git")
                .arg("-C")
                .arg(dir)
                .args(["status", "--porcelain", "--untracked-files=all"])
                .output()
                .expect("git status");
            String::from_utf8(o.stdout).unwrap()
        };
        assert_eq!(
            status(tmp.path()),
            "",
            "provisioned skills read as untracked"
        );

        let exclude = tmp.path().join(".git").join("info").join("exclude");
        let first = std::fs::read_to_string(&exclude).unwrap();
        provision_fleet_skills_into(&skills_dir, &registry, None).expect("provision again");
        assert_eq!(std::fs::read_to_string(&exclude).unwrap(), first);
        assert!(first.lines().any(|l| l == "/.claude/skills/coord-revive/"));
    }

    #[test]
    fn bundled_skills_have_no_operator_local_paths() {
        // Mirrors `fleet_commands::tests::staged_fleet_commands_have_no_plan_path_hardcodes`,
        // but scoped to genuinely OPERATOR-LOCAL absolutes. These bodies ship to
        // every fleet device, so a path rooted on one operator's machine is a
        // dead pointer everywhere else.
        //
        // Deliberately NOT forbidding `qontinui-dev-notes/plans` the way the
        // command guard does: five of these skills cite a design plan as further
        // reading, in the documented `<workspace-root>/…` form, and a citation is
        // not an instruction to read a path. See this module's PR for the
        // separate question of whether those citations should be slug-only.
        const FORBIDDEN: &[&str] = &[
            "D:/qontinui-root",
            "D:\\qontinui-root",
            "C:/Users/",
            "/home/",
        ];
        let mut checked = 0usize;
        let mut placeholders = 0usize;
        check_paths(&FLEET_SKILLS, FORBIDDEN, &mut checked, &mut placeholders);
        assert!(checked > 0, "no skill files scanned — guard went stale");
        // The exemption below is only auditable if it says what it admitted. A
        // control that leaves no artifact is indistinguishable from an absent
        // one, so print the count rather than exempting silently.
        println!(
            "bundled-skill operator-local-path guard: {checked} file(s) scanned, \
             {placeholders} documented placeholder(s) exempted"
        );
    }

    #[test]
    fn bundled_shell_scripts_are_lf_only() {
        // `include_dir` embeds the WORKING COPY bytes at build time. A `.sh`
        // carrying CRLF is a script that dies on every Linux fleet device with
        // `bad interpreter: /bin/bash^M` — and it fails at the point of USE, far
        // from the build that embedded it. `.gitattributes` (`* text=auto
        // eol=lf`) makes a fresh checkout LF, so CI would not reproduce a CRLF
        // authored on a Windows box with attributes disabled; this guard is what
        // catches it.
        let mut scripts = 0usize;
        check_lf(&FLEET_SKILLS, &mut scripts);
        assert!(
            scripts > 0,
            "no bundled shell scripts scanned — either the bundle lost its              helper scripts or this guard's extension probe went stale"
        );
    }

    fn check_lf(dir: &Dir<'_>, scripts: &mut usize) {
        for file in dir.files() {
            if file.path().extension().and_then(|e| e.to_str()) != Some("sh") {
                continue;
            }
            *scripts += 1;
            assert!(
                !file.contents().contains(&b'\r'),
                "bundled shell script {} contains a carriage return — it is written                  verbatim onto fleet devices and CRLF makes bash fail with                  `bad interpreter: /bin/bash^M`; re-save it LF-only",
                file.path().display()
            );
        }
        for sub in dir.dirs() {
            check_lf(sub, scripts);
        }
    }

    /// An ELIDED segment immediately after an operator-local prefix marks a
    /// documentation PLACEHOLDER, not a path rooted on anybody's machine.
    ///
    /// Two spellings, because documentation uses two: a named hole
    /// (`C:/Users/<windows-user>/…`) and an elision (`C:/Users/.../Temp/…`).
    /// They are the same claim — *some* user, unspecified — written two ways.
    ///
    /// This guard's PROPERTY is stated in its own doc comment: these bodies
    /// ship to every fleet device, so *a path rooted on one operator's machine*
    /// is a dead pointer everywhere else. Its TEST was a bare `contains`, and
    /// the two came apart on 2026-09-03. Syncing
    /// `coord-revive/coord-revive.sh` from qontinui-claude-config brought in:
    ///
    /// ```text
    /// # `C:/Users/<windows-user>/AppData/Local/Temp/tmp.ABC/c5/proj`. MSYS rewrites
    /// ```
    ///
    /// — an illustrative example, inside a comment, explaining how MSYS
    /// rewrites paths. It is rooted on nobody's machine and is a dead pointer
    /// for no one, yet the substring test flagged it. That is a proxy that has
    /// drifted from the property it stands for, and the fix is to test the
    /// property directly rather than bend the documentation to satisfy the
    /// proxy.
    ///
    /// The elision arm was added on 2026-09-05, by the same route and for the
    /// same reason: bundling `coord-revive/approval-half-test.sh` brought in
    ///
    /// ```text
    /// # `MSYS2_ENV_CONV_EXCL` naming it, MSYS rewrites it to `C:/Users/.../Temp/...`,
    /// ```
    ///
    /// — again an illustrative example, inside a comment, about MSYS path
    /// rewriting, and again rooted on nobody's machine. The property has not
    /// moved; only the spelling of the hole did.
    ///
    /// `C:/Users/<x>`, `C:/Users/...` and `/home/<user>` are generic;
    /// `C:/Users/spinak` and `/home/spinak` are exactly what this guard exists
    /// to catch, and both still fail — neither `s` nor `.` twice-over opens a
    /// hole. The two `D:` roots are unaffected by either arm: nothing is ever
    /// spelled `D:/qontinui-root<` or `D:/qontinui-root...`, so no exemption
    /// widens them.
    const PLACEHOLDER_OPEN: u8 = b'<';

    /// The other spelling of the same hole: `.../` elides one or more segments.
    /// Three dots, not two — `..` is an ordinary relative-path component and
    /// admitting it would exempt a real path that merely walks upward.
    const PLACEHOLDER_ELISION: &str = "...";

    /// Does the text FOLLOWING an operator-local prefix open a documented hole
    /// rather than continue a concrete path?
    fn is_documented_placeholder(rest: &str) -> bool {
        rest.as_bytes().first() == Some(&PLACEHOLDER_OPEN) || rest.starts_with(PLACEHOLDER_ELISION)
    }

    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn check_paths(
        dir: &Dir<'_>,
        forbidden: &[&str],
        checked: &mut usize,
        placeholders: &mut usize,
    ) {
        for file in dir.files() {
            let Some(text) = file.contents_utf8() else {
                continue;
            };
            for pat in forbidden {
                for (idx, _) in text.match_indices(pat) {
                    let rest = &text[idx + pat.len()..];
                    if is_documented_placeholder(rest) {
                        *placeholders += 1;
                        continue;
                    }
                    panic!(
                        "bundled skill file {} contains operator-local path {pat:?} — it ships \
                         to every fleet device, where that path does not exist; rewrite it in \
                         src-tauri/src/fleet_skills/{}. (A documented placeholder — {pat:?}<name> \
                         or the elided {pat:?}... — is exempt; this match was a concrete path.)",
                        file.path().display(),
                        file.path().display()
                    );
                }
            }
            *checked += 1;
        }
        for sub in dir.dirs() {
            check_paths(sub, forbidden, checked, placeholders);
        }
    }

    /// The exemption's NEGATIVE half, pinned directly rather than only in prose.
    ///
    /// A widening that quietly admitted a concrete path would leave every
    /// bundled body unguarded while the suite still went green, and the guard
    /// above cannot notice: it only ever sees the corpus, which today contains
    /// no operator-rooted path to catch it out. So state both directions on
    /// inputs the corpus does not supply.
    #[test]
    fn a_placeholder_is_a_hole_not_a_concrete_path() {
        // Holes, both spellings.
        assert!(is_documented_placeholder("<windows-user>/AppData"));
        assert!(is_documented_placeholder(".../Temp/..."));
        // Concrete paths — exactly what the guard exists to catch.
        assert!(!is_documented_placeholder("spinak/AppData"));
        assert!(!is_documented_placeholder("jspin"));
        // `..` is an ordinary relative component, not an elision.
        assert!(!is_documented_placeholder("../sibling"));
        // The prefix ending the file is a concrete-enough match to report.
        assert!(!is_documented_placeholder(""));
    }

    /// A bundled runbook that cites a sidecar the bundle does not carry is a
    /// dead pointer on exactly the device this module exists to serve.
    ///
    /// Measured 2026-09-05: `coord-revive/SKILL.md` said
    /// `Self-test: .claude/skills/coord-revive/approval-half-test.sh` while that
    /// file existed only in `qontinui-claude-config`. A device with no config
    /// checkout — the whole reason this module bundles anything — was
    /// provisioned the citation and not the file. That is the same class as a
    /// bundled copy drifting from its source (PR #1341), one step further out:
    /// not a stale file, an absent one.
    ///
    /// `qontinui-claude-config`'s `skill_bundle_unbundled` reports this from the
    /// OTHER side, but it is advisory there, never gates, and cannot run in this
    /// repository's CI at all — it needs both checkouts. This is the half that
    /// runs where the bundle is built.
    ///
    /// **Scope, deliberately.** Only citations into a skill the bundle ALREADY
    /// carries are enforced. A citation of a skill the runner does not bundle at
    /// all is a choice, not a defect — the same line the config-side check draws
    /// — so those are counted and printed rather than failed. Whether a cited
    /// file is one the skill NEEDS is a question about what its `SKILL.md`
    /// invokes, which is a parsing problem this guard declines just as its
    /// config-side sibling does; it states the fact and stops.
    #[test]
    fn bundled_skill_citations_resolve_inside_the_bundle() {
        let mut c = Citations::default();
        check_citations(&FLEET_SKILLS, &mut c);
        assert!(
            c.scanned > 0,
            "no skill files scanned — either the bundle lost its files or this \
             guard's traversal went stale"
        );
        // Same reason the operator-local-path guard prints its counts: a control
        // that leaves no artifact is indistinguishable from an absent one, and
        // this one's two exemptions are the part worth seeing.
        println!(
            "bundled-skill citation guard: {} file(s) scanned, {} in-bundle \
             citation(s) resolved, {} to skills this bundle does not carry, \
             {} naming a directory rather than a file (both out of scope by design)",
            c.scanned, c.resolved, c.foreign, c.directories
        );
    }

    /// What one pass of [`check_citations`] saw. A struct rather than four
    /// `&mut usize` because the two exemptions are only meaningful next to the
    /// count they were taken out of.
    #[derive(Default)]
    struct Citations {
        /// Files whose text was scanned for citations.
        scanned: usize,
        /// Citations naming a bundled skill's bundled file.
        resolved: usize,
        /// Citations naming a skill this bundle does not carry.
        foreign: usize,
        /// Citations naming a DIRECTORY inside a bundled skill. No skill is
        /// laid out that way today — [`SKILL_MANIFEST`] plus flat helper
        /// scripts is the shape — so this is a latent case rather than a live
        /// one, exempted so that adding a nested layout does not fail a guard
        /// whose two-component parser was never about nesting.
        directories: usize,
    }

    /// How a skill file spells a path to another file of the bundle — the
    /// location `claude` resolves a PROJECT skill at, and the location
    /// [`provision_fleet_skills_for_session`] writes this tree to.
    const SKILL_CITATION_PREFIX: &str = ".claude/skills/";

    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn check_citations(dir: &Dir<'_>, c: &mut Citations) {
        for file in dir.files() {
            let Some(text) = file.contents_utf8() else {
                continue;
            };
            for (idx, _) in text.match_indices(SKILL_CITATION_PREFIX) {
                let rest = &text[idx + SKILL_CITATION_PREFIX.len()..];
                let Some((skill, sidecar)) = split_skill_citation(rest) else {
                    continue;
                };
                if FLEET_SKILLS.get_dir(skill).is_none() {
                    c.foreign += 1;
                    continue;
                }
                let rel = Path::new(skill).join(sidecar);
                if FLEET_SKILLS.get_file(&rel).is_some() {
                    c.resolved += 1;
                    continue;
                }
                if FLEET_SKILLS.get_dir(&rel).is_some() {
                    c.directories += 1;
                    continue;
                }
                panic!(
                    "bundled skill file {} cites {SKILL_CITATION_PREFIX}{skill}/{sidecar}, and \
                     '{skill}' IS bundled — without that file. Every spawned session is \
                     provisioned from this bundle, so on a device with no \
                     qontinui-claude-config checkout the citation resolves to nothing, which \
                     is the state this module exists to prevent. Add \
                     src-tauri/src/fleet_skills/{skill}/{sidecar}, or stop citing it.",
                    file.path().display()
                );
            }
            c.scanned += 1;
        }
        for sub in dir.dirs() {
            check_citations(sub, c);
        }
    }

    /// `(skill, sidecar)` out of the text following a `.claude/skills/` citation,
    /// or `None` when it names a directory rather than a file in one.
    ///
    /// A component runs to the first character a filename here does not use, so
    /// the surrounding prose ends it — a citation inside backticks, followed by
    /// a comma, or at the end of a sentence all yield the bare name. The one
    /// case that needs saying: a trailing `.` is TRIMMED rather than folded into
    /// the filename, because `…/coord-revive.sh.` closing a sentence names
    /// `coord-revive.sh`, and a guard that looked for `coord-revive.sh.` would
    /// report a missing file that is sitting right there.
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn split_skill_citation(rest: &str) -> Option<(&str, &str)> {
        #[expect(
            clippy::string_slice,
            reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
        )]
        fn component(s: &str) -> &str {
            let end = s
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')))
                .unwrap_or(s.len());
            &s[..end]
        }
        let skill = component(rest);
        if skill.is_empty() {
            return None;
        }
        let sidecar = component(rest[skill.len()..].strip_prefix('/')?).trim_end_matches('.');
        if sidecar.is_empty() {
            return None;
        }
        Some((skill, sidecar))
    }

    /// The citation parser's own controls. The guard above can only ever fail
    /// on the corpus it is given; these pin what it makes of shapes the corpus
    /// happens not to contain today.
    #[test]
    fn a_skill_citation_parses_to_its_two_components() {
        assert_eq!(
            split_skill_citation("coord-revive/coord-revive.sh, pinned equal"),
            Some(("coord-revive", "coord-revive.sh"))
        );
        assert_eq!(
            split_skill_citation("coord-revive/approval-half-test.sh`, on the guard"),
            Some(("coord-revive", "approval-half-test.sh"))
        );
        // A sentence-final citation names the file, not the file plus a period.
        assert_eq!(
            split_skill_citation("pr-status/pr-status.sh."),
            Some(("pr-status", "pr-status.sh"))
        );
        // A directory citation names no file, so there is nothing to resolve.
        assert_eq!(split_skill_citation("coord-pr-label/"), None);
        assert_eq!(split_skill_citation("coord-revive"), None);
        assert_eq!(split_skill_citation("coord-revive isn't a path"), None);
    }

    // -- the embedded floor as the resolver sees it --------------------------

    /// The embedded floor `crate::agent_skills` resolves over is exactly the
    /// `include_dir!` tree — same skills, same relative paths, same bytes.
    ///
    /// The two representations are separate code paths now (a `Dir` walk and a
    /// `files` map), so a drift between them would silently change what a
    /// device with no account receives while every other test still passed.
    #[test]
    fn embedded_skills_mirror_the_include_dir_tree() {
        let skills = embedded_skills();
        assert_eq!(
            skills.len(),
            embedded_skill_count(),
            "one resolved skill per embedded directory"
        );
        let total: usize = skills.iter().map(|s| s.files.len()).sum();
        assert_eq!(
            total,
            embedded_skill_file_count(),
            "every embedded FILE must appear in the resolved floor"
        );
        for skill in &skills {
            assert_eq!(skill.source, AgentSkillSource::Builtin);
            for (rel, text) in &skill.files {
                let embedded = FLEET_SKILLS
                    .get_file(std::path::Path::new(&skill.name).join(rel))
                    .unwrap_or_else(|| panic!("{}/{rel} should be embedded", skill.name));
                assert_eq!(
                    embedded.contents_utf8(),
                    Some(text.as_str()),
                    "{}/{rel} must mirror the embedded bytes",
                    skill.name
                );
            }
        }
    }

    /// Every embedded file is UTF-8 text. [`embedded_skills`] DROPS anything
    /// that is not, because the served layer this floor mirrors carries text
    /// only — so a binary asset added to the tree would be written by the old
    /// `Dir` walk and silently absent from the resolved floor. This is the
    /// guard that turns that into a failing test instead of a missing file.
    #[test]
    fn every_embedded_file_is_text() {
        fn walk(dir: &Dir<'_>, seen: &mut usize) {
            for file in dir.files() {
                assert!(
                    file.contents_utf8().is_some(),
                    "embedded skill file {} is not UTF-8; the resolved floor carries \
                     text only, so it would be provisioned by nothing. Keep the bundle \
                     text-only, or teach `embedded_skills` a byte-carrying representation.",
                    file.path().display()
                );
                *seen += 1;
            }
            for sub in dir.dirs() {
                walk(sub, seen);
            }
        }
        let mut seen = 0usize;
        walk(&FLEET_SKILLS, &mut seen);
        assert!(seen > 0, "no embedded files scanned — guard went stale");
    }

    /// Whatever this binary embeds must satisfy every rule a SERVED unit does.
    /// An embedded default the resolver would reject is a default nobody can
    /// ever receive over the account layer, and it is also a bundle whose own
    /// self-references do not survive provisioning (`agent_skills::self_path`).
    #[test]
    fn embedded_skills_are_provisionable() {
        for skill in embedded_skills() {
            let unit = skill_unit(&skill.name, skill.files.clone());
            crate::agent_skills::validate_override(&unit, AgentSkillSource::Served).unwrap_or_else(
                |e| panic!("embedded skill {:?} is not provisionable: {e}", skill.name),
            );
        }
    }

    // -- the served layer ----------------------------------------------------

    /// A registry over the SHIPPED floor plus one account skill that replaces a
    /// bundled one BY NAME.
    fn registry_with(
        units: Vec<qontinui_types::agent_text_units::AgentTextUnit>,
    ) -> AgentSkillRegistry {
        let mut registry = AgentSkillRegistry::new();
        let accepted = registry.set_overrides(units, AgentSkillSource::Served);
        assert!(accepted > 0, "the fixture's units must all validate");
        registry
    }

    /// A repository that tracks only a skill of its OWN (qontinui-studio tracks
    /// `.claude/skills/launch-kit/`) does not version the bundle: every
    /// embedded skill is still written and nothing is skipped.
    #[test]
    fn a_repo_tracking_only_its_own_skill_still_gets_every_bundled_one() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");
        std::fs::create_dir_all(skills_dir.join("launch-kit")).unwrap();
        crate::provision_guard::test_support::git_init(tmp.path());
        let own = skills_dir.join("launch-kit").join(SKILL_MANIFEST);
        std::fs::write(&own, b"# the repo's own skill\n").unwrap();
        crate::provision_guard::test_support::git_add(tmp.path(), &own);

        let out = provision_fleet_skills_into(&skills_dir, &AgentSkillRegistry::new(), None)
            .expect("provision");

        assert!(out.skipped.is_empty(), "got {:?}", out.skipped);
        for skill in embedded_skills() {
            assert!(
                skills_dir.join(&skill.name).join(SKILL_MANIFEST).exists(),
                "{} must still be provisioned",
                skill.name
            );
        }
    }

    /// In a checkout that versions `.claude/skills`, an ACCOUNT skill with no
    /// embedded counterpart is outside the roster — no commit of the repo will
    /// ever add it — so it is written, while an absent builtin is withheld.
    #[test]
    fn an_account_only_skill_is_still_written_in_a_root_versioned_checkout() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");
        std::fs::create_dir_all(skills_dir.join("coord-revive")).unwrap();
        crate::provision_guard::test_support::git_init(tmp.path());
        let tracked = skills_dir.join("coord-revive").join(SKILL_MANIFEST);
        std::fs::write(&tracked, b"# the repo's own skill\n").unwrap();
        crate::provision_guard::test_support::git_add(tmp.path(), &tracked);

        let novel = "account-only-skill";
        assert!(embedded_skills().iter().all(|s| s.name != novel));
        let registry = registry_with(vec![skill_unit(
            novel,
            bundle(&[("SKILL.md", "# my own skill\n")]),
        )]);
        let out = provision_fleet_skills_into(&skills_dir, &registry, None).expect("provision");

        assert!(
            skills_dir.join(novel).join(SKILL_MANIFEST).exists(),
            "the account-only skill is written"
        );
        assert!(
            !out.skipped.iter().any(|s| s.unit.starts_with(novel)),
            "got {:?}",
            out.skipped
        );
        let absent_builtin = embedded_skills()
            .into_iter()
            .find(|s| s.name != "coord-revive")
            .expect("a second embedded skill");
        assert!(
            !skills_dir.join(&absent_builtin.name).exists(),
            "an absent builtin is still withheld in a versioned checkout"
        );
    }

    /// A builtin's roster is its EMBEDDED (and canonical) file list, not the
    /// account override's: an override's extra file is a path no commit adds,
    /// so it is written in a versioned checkout.
    #[test]
    fn an_override_extra_file_of_a_builtin_is_written_in_a_root_versioned_checkout() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");
        std::fs::create_dir_all(skills_dir.join("coord-revive")).unwrap();
        crate::provision_guard::test_support::git_init(tmp.path());
        let tracked = skills_dir.join("coord-revive").join(SKILL_MANIFEST);
        std::fs::write(&tracked, b"# the repo's own skill\n").unwrap();
        crate::provision_guard::test_support::git_add(tmp.path(), &tracked);

        let registry = registry_with(vec![skill_unit(
            "coord-revive",
            bundle(&[
                ("SKILL.md", "# my own coord-revive\n"),
                ("override-extra.sh", "echo extra\n"),
            ]),
        )]);
        let out = provision_fleet_skills_into(&skills_dir, &registry, None).expect("provision");

        assert!(
            skills_dir
                .join("coord-revive")
                .join("override-extra.sh")
                .exists(),
            "an override-only file is outside the roster, so it is written; got {:?}",
            out.skipped
        );
        assert!(
            out.skipped
                .iter()
                .any(|s| s.reason == crate::capability_manifest::SkipReason::RootVersioned),
            "the checkout must read as versioned, or this test proves nothing; got {:?}",
            out.skipped
        );
    }

    /// The other half: a checkout tracking only an embedded SIDECAR that an
    /// account override drops still versions the tree — the roster is the
    /// embedded file list — so absent builtins are withheld there.
    #[test]
    fn a_tracked_sidecar_an_override_drops_still_marks_the_checkout_versioned() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");
        std::fs::create_dir_all(skills_dir.join("coord-revive")).unwrap();
        crate::provision_guard::test_support::git_init(tmp.path());
        let sidecar = skills_dir.join("coord-revive").join("coord-revive.sh");
        std::fs::write(&sidecar, b"#!/bin/sh\n").unwrap();
        crate::provision_guard::test_support::git_add(tmp.path(), &sidecar);

        let registry = registry_with(vec![skill_unit(
            "coord-revive",
            bundle(&[("SKILL.md", "# my own coord-revive\n")]),
        )]);
        let out = provision_fleet_skills_into(&skills_dir, &registry, None).expect("provision");

        let absent_builtin = embedded_skills()
            .into_iter()
            .find(|s| s.name != "coord-revive")
            .expect("a second embedded skill");
        assert!(
            !skills_dir.join(&absent_builtin.name).exists(),
            "the checkout versions the tree through the sidecar, so an absent builtin is withheld"
        );
        assert!(
            out.skipped
                .iter()
                .any(|s| s.reason == crate::capability_manifest::SkipReason::RootVersioned),
            "got {:?}",
            out.skipped
        );
    }

    /// A served override REPLACES the embedded default of the same name: the
    /// override's bundle is the whole resolved bundle for that skill, so on a
    /// fresh destination the default's sibling helper scripts are never
    /// written.
    #[test]
    fn a_served_override_replaces_the_embedded_skill_by_name() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");

        let registry = registry_with(vec![skill_unit(
            "coord-revive",
            bundle(&[("SKILL.md", "# my own coord-revive\n")]),
        )]);
        let out = provision_fleet_skills_into(&skills_dir, &registry, None).expect("provision");
        assert!(out.skipped.is_empty(), "nothing here is git-tracked");

        let dir = skills_dir.join("coord-revive");
        assert_eq!(
            manifest_body(&dir.join(SKILL_MANIFEST)),
            "# my own coord-revive\n",
            "the served body must win over the embedded default"
        );
        assert!(
            !dir.join("coord-revive.sh").exists(),
            "the override's bundle is the whole resolved bundle, so the default's \
             helper script is never written to a fresh destination"
        );
        // Every OTHER embedded skill is untouched by the override.
        assert!(skills_dir.join("preflight").join(SKILL_MANIFEST).exists());
    }

    /// **The replacement is per-FILE, not per-DIRECTORY — stated, not implied.**
    ///
    /// The provisioner is deliberately not a mirror (see
    /// [`provision_fleet_skills_into`]), so a destination already provisioned
    /// from the embedded floor keeps the default's helper script beside the
    /// override's new `SKILL.md`. The same-directory assertion in the test above
    /// holds only because that destination is fresh, and a reader is entitled to
    /// know which of the two facts they are looking at.
    ///
    /// This is a documented consequence, not a defect to fix by deletion:
    /// removing files from a session's `.claude/skills/` on the strength of a
    /// remote list is a much larger hazard than a stale sibling — and the stale
    /// sibling here is EMBEDDED content, reviewed in this repository, which is
    /// also why it legitimately keeps its `0o755`.
    #[test]
    fn a_stale_embedded_sibling_survives_a_later_override() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");

        // Pass 1: the embedded floor, including `coord-revive/coord-revive.sh`.
        provision_fleet_skills_into(&skills_dir, &AgentSkillRegistry::new(), None).expect("pass 1");
        let helper = skills_dir.join("coord-revive").join("coord-revive.sh");
        assert!(
            helper.exists(),
            "the embedded helper script should have landed"
        );

        // Pass 2: an override whose bundle is SKILL.md only.
        let registry = registry_with(vec![skill_unit(
            "coord-revive",
            bundle(&[("SKILL.md", "# my own coord-revive\n")]),
        )]);
        provision_fleet_skills_into(&skills_dir, &registry, None).expect("pass 2");

        assert_eq!(
            manifest_body(&skills_dir.join("coord-revive").join(SKILL_MANIFEST)),
            "# my own coord-revive\n",
            "the override still replaces the file it names"
        );
        assert!(
            helper.exists(),
            "and the default's helper script REMAINS — the provisioner is not a mirror. \
             If this ever starts failing, a pruning step was added: update this test and \
             `provision_fleet_skills_into`'s doc together."
        );
    }

    /// **Falsification gate for the prefix-collision class.** A served bundle
    /// may carry both `a` and `a/b.md`: each key passes every per-key validator,
    /// and `AgentTextUnitFiles` is a `BTreeMap`, so `a` is written FIRST as a
    /// regular file and `create_dir_all("a")` then fails `EEXIST` — half the
    /// skill on disk and, before this was refused, every later skill abandoned.
    #[test]
    fn a_file_that_is_also_a_directory_prefix_is_refused_whole() {
        let files = bundle(&[
            ("SKILL.md", "# probe\n"),
            ("a", "i am a file\n"),
            ("a/b.md", "i need `a` to be a directory\n"),
        ]);
        // The resolver refuses it, so it never becomes an override at all.
        let err = crate::agent_skills::validate_override(
            &skill_unit("probe", files.clone()),
            AgentSkillSource::Served,
        )
        .expect_err("a prefix collision must be refused");
        assert!(err.contains("directory prefix"), "{err}");

        // And the provisioner refuses it a second time, when handed one
        // directly — the layer that actually joins the path.
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");
        let mut registry = AgentSkillRegistry::from_embedded(&[]);
        registry.set_unvalidated_overrides(vec![ResolvedSkill {
            name: "probe".to_string(),
            files,
            source: AgentSkillSource::Served,
        }]);
        let out = provision_fleet_skills_into(&skills_dir, &registry, None).expect("provision");
        assert_eq!(out.written, 0, "nothing of the skill may land");
        assert!(
            !skills_dir.join("probe").join(SKILL_MANIFEST).exists(),
            "not even the good half"
        );
        assert_eq!(out.skipped.len(), 1);
        assert_eq!(out.skipped[0].unit, "probe/*");
    }

    /// **One unwritable file must not cost the session every skill after it.**
    /// The failure is recorded against the file that caused it.
    #[test]
    fn one_unwritable_file_is_skipped_and_the_rest_still_land() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");
        // It sorts first in the embedded bundle and holds one file, so a naive `?`
        // here would abandon everything.
        let out = crate::fleet_agents::test_support::failing_writes(
            "audience-task-analysis/SKILL.md",
            || provision_fleet_skills_into(&skills_dir, &AgentSkillRegistry::new(), None),
        )
        .expect("the pass must not abort");

        assert_eq!(out.skipped.len(), 1, "got {:?}", out.skipped);
        assert!(matches!(
            &out.skipped[0].reason,
            capability_manifest::SkipReason::WriteFailed(why) if why.contains("injected")
        ));
        assert!(out.skipped[0].unit.ends_with(SKILL_MANIFEST));
        assert_eq!(
            out.written,
            embedded_skill_file_count() - 1,
            "every other embedded file must still land"
        );
    }

    /// A directory where the `SKILL.md` belongs is nothing this runner made: its
    /// skill is kept, and every other skill still lands.
    #[test]
    fn a_directory_in_place_of_a_manifest_keeps_that_skill() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");
        let occupied = skills_dir.join("coord-pr-label").join(SKILL_MANIFEST);
        std::fs::create_dir_all(&occupied).expect("occupy the destination with a directory");

        let out = provision_fleet_skills_into(&skills_dir, &AgentSkillRegistry::new(), None)
            .expect("the pass must not abort");

        assert_eq!(out.skipped.len(), 1, "got {:?}", out.skipped);
        assert!(kept_reason(&out, "coord-pr-label").contains("is not a regular file"));
        assert!(skills_dir.join("preflight").join(SKILL_MANIFEST).exists());
    }

    /// A served skill with no embedded counterpart is additive.
    #[test]
    fn a_served_skill_with_no_embedded_counterpart_is_additive() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");

        let registry = registry_with(vec![skill_unit(
            "account-only-skill",
            bundle(&[("SKILL.md", "# account only\n")]),
        )]);
        provision_fleet_skills_into(&skills_dir, &registry, None).expect("provision");
        assert_eq!(
            manifest_body(&skills_dir.join("account-only-skill").join(SKILL_MANIFEST)),
            "# account only\n"
        );
    }

    /// A skill bundle carrying a subdirectory lands as a subdirectory.
    #[test]
    fn nested_relative_paths_land_under_the_skill_dir() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");

        let registry = registry_with(vec![skill_unit(
            "nested-probe",
            bundle(&[
                ("SKILL.md", "# nested-probe\n"),
                ("reference/verdicts.md", "# verdicts\n"),
            ]),
        )]);
        provision_fleet_skills_into(&skills_dir, &registry, None).expect("provision");
        assert!(skills_dir
            .join("nested-probe")
            .join("reference")
            .join("verdicts.md")
            .exists());
    }

    /// `source=` on a `SKILL.md` names the layer that supplied it, and helper
    /// files beside it are never stamped.
    #[test]
    fn a_served_manifest_is_stamped_served_and_its_helpers_are_not() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");
        let registry = registry_with(vec![skill_unit(
            "coord-revive",
            bundle(&[
                ("SKILL.md", "---\nname: coord-revive\n---\n# served\n"),
                ("coord-revive.sh", "#!/usr/bin/env bash\necho hi\n"),
            ]),
        )]);
        provision_fleet_skills_into(&skills_dir, &registry, None).expect("provision");
        let dir = skills_dir.join("coord-revive");
        let text = std::fs::read_to_string(dir.join(SKILL_MANIFEST)).unwrap();
        let line = crate::provenance::provenance_consistent(&text).expect("self-consistent");
        assert_eq!(line.source, "served");
        assert_eq!(
            line.canonical,
            "qontinui-claude-config:.claude/skills/coord-revive/SKILL.md"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("coord-revive.sh")).unwrap(),
            "#!/usr/bin/env bash\necho hi\n",
            "a helper script is written byte-for-byte"
        );
    }

    // -- the canonical rung ----------------------------------------------------

    /// A canonical snapshot of `coord-revive` with an extension-less helper
    /// committed `100755` and a `.sh` committed `100644`.
    fn canonical_coord_revive(root: &std::path::Path) -> crate::canonical_corpus::CanonicalSkills {
        use crate::canonical_corpus::test_support::{chmod_x, mirror, remote_with};
        let url = remote_with(
            root,
            &[
                (
                    ".claude/skills/coord-revive/SKILL.md",
                    "---\nname: coord-revive\ndescription: canonical\n---\n# canonical coord-revive\n",
                ),
                (".claude/skills/coord-revive/probe", "#!/bin/sh\necho canonical\n"),
                (".claude/skills/coord-revive/coord-revive.sh", "#!/usr/bin/env bash\necho canonical\n"),
            ],
        );
        chmod_x(root, ".claude/skills/coord-revive/probe");
        let m = mirror(root, &url);
        let snapshot = m.refresh().expect("refresh");
        let loaded = m
            .load(&snapshot, &[], &["coord-revive"])
            .expect("load")
            .skills;
        assert!(
            loaded.skills.contains_key("coord-revive"),
            "fixture must validate"
        );
        loaded
    }

    /// The canonical copy replaces the embedded default by name, stamps its
    /// manifest `source=canonical` with the snapshot's sha, and leaves every
    /// other embedded skill embedded.
    #[test]
    fn a_canonical_skill_replaces_the_embedded_default() {
        let fixture = tempfile::tempdir().unwrap();
        let canonical = canonical_coord_revive(fixture.path());
        let tmp = tempfile::tempdir().unwrap();
        let skills_dir = tmp.path().join(".claude").join("skills");
        let out =
            provision_fleet_skills_into(&skills_dir, &AgentSkillRegistry::new(), Some(&canonical))
                .expect("provision");
        assert!(out.skipped.is_empty(), "{:?}", out.skipped);
        assert!(out.is_complete());

        let dir = skills_dir.join("coord-revive");
        let text = std::fs::read_to_string(dir.join(SKILL_MANIFEST)).unwrap();
        let line = crate::provenance::provenance_consistent(&text).expect("self-consistent");
        assert_eq!(line.source, "canonical");
        assert_eq!(
            line.canonical_sha.as_deref(),
            Some(canonical.snapshot.short())
        );
        assert!(manifest_body(&dir.join(SKILL_MANIFEST)).contains("# canonical coord-revive"));
        assert_eq!(
            std::fs::read_to_string(dir.join("probe")).unwrap(),
            "#!/bin/sh\necho canonical\n"
        );

        // Another embedded skill is untouched by the canonical rung.
        let other = crate::provenance::provenance_consistent(
            &std::fs::read_to_string(skills_dir.join("preflight").join(SKILL_MANIFEST)).unwrap(),
        )
        .unwrap();
        assert_eq!(other.source, "builtin");
        assert_eq!(other.canonical_sha, None);
    }

    /// Git's mode decides executability for a canonical skill: the
    /// extension-less helper committed `100755` is executable, and a `.sh`
    /// committed `100644` is NOT — the extension heuristic does not apply.
    #[cfg(unix)]
    #[test]
    fn a_canonical_skill_takes_its_modes_from_git() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = tempfile::tempdir().unwrap();
        let canonical = canonical_coord_revive(fixture.path());
        let tmp = tempfile::tempdir().unwrap();
        let skills_dir = tmp.path().join(".claude").join("skills");
        provision_fleet_skills_into(&skills_dir, &AgentSkillRegistry::new(), Some(&canonical))
            .expect("provision");
        let dir = skills_dir.join("coord-revive");
        let mode = |rel: &str| {
            std::fs::metadata(dir.join(rel))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(
            mode("probe"),
            0o755,
            "an extension-less helper git records 100755"
        );
        assert_eq!(mode("coord-revive.sh"), 0o644, "a .sh git records 100644");
        assert_eq!(mode(SKILL_MANIFEST), 0o644);
    }

    /// An account skill outranks the canonical copy.
    #[test]
    fn an_account_skill_outranks_the_canonical_copy() {
        let fixture = tempfile::tempdir().unwrap();
        let canonical = canonical_coord_revive(fixture.path());
        let tmp = tempfile::tempdir().unwrap();
        let skills_dir = tmp.path().join(".claude").join("skills");
        let registry = registry_with(vec![skill_unit(
            "coord-revive",
            bundle(&[("SKILL.md", "# my own coord-revive\n")]),
        )]);
        provision_fleet_skills_into(&skills_dir, &registry, Some(&canonical)).expect("provision");
        let dir = skills_dir.join("coord-revive");
        let text = std::fs::read_to_string(dir.join(SKILL_MANIFEST)).unwrap();
        assert_eq!(
            crate::provenance::provenance_consistent(&text)
                .unwrap()
                .source,
            "served"
        );
        assert_eq!(
            manifest_body(&dir.join(SKILL_MANIFEST)),
            "# my own coord-revive\n"
        );
        assert!(
            !dir.join("probe").exists(),
            "the canonical bundle was not written"
        );
    }

    /// With no canonical snapshot (first spawn after boot, or every refresh
    /// failed) the embedded floor is written exactly as before.
    #[test]
    fn no_canonical_snapshot_is_the_embedded_floor() {
        let tmp = tempfile::tempdir().unwrap();
        let skills_dir = tmp.path().join(".claude").join("skills");
        let out = provision_fleet_skills_into(&skills_dir, &AgentSkillRegistry::new(), None)
            .expect("provision");
        let mut expected = 0usize;
        check_dir(&FLEET_SKILLS, &skills_dir, &mut expected);
        assert_eq!(out.written, expected);
    }

    /// **A tracked file outranks a served override.** The account layer decides
    /// what this binary would write, never whether it may replace a
    /// repository's committed content — so the repo's own `SKILL.md` survives
    /// an override that names it, and the skip is reported WITH its reason.
    #[test]
    fn a_tracked_destination_outranks_a_served_override() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");
        std::fs::create_dir_all(skills_dir.join("coord-revive")).unwrap();
        crate::provision_guard::test_support::git_init(tmp.path());

        let tracked = skills_dir.join("coord-revive").join(SKILL_MANIFEST);
        std::fs::write(&tracked, b"# the repo's own skill\n").unwrap();
        crate::provision_guard::test_support::git_add(tmp.path(), &tracked);

        let registry = registry_with(vec![skill_unit(
            "coord-revive",
            bundle(&[("SKILL.md", "# the account's override\n")]),
        )]);
        let out = provision_fleet_skills_into(&skills_dir, &registry, None).expect("provision");

        assert_eq!(
            std::fs::read_to_string(&tracked).unwrap(),
            "# the repo's own skill\n",
            "a tracked destination must keep the repo's content, override or not"
        );
        assert!(
            out.skipped.iter().any(|s| s.reason
                == crate::capability_manifest::SkipReason::GitTracked
                && s.unit.ends_with(SKILL_MANIFEST)),
            "the skip must be reported with its reason, got {:?}",
            out.skipped
        );
        assert!(out.is_degraded(), "a skipped unit means the pass degraded");
    }

    /// **Falsification gate, at the layer that joins the path.** A registry
    /// carrying a traversal path — built directly, bypassing
    /// `validate_override` — must write nothing at all for that skill, and in
    /// particular nothing outside the skill's own directory.
    #[test]
    fn the_provisioner_refuses_a_traversal_path_it_is_handed_directly() {
        for bad in [
            "../../ESCAPED.md",
            "../ESCAPED.md",
            "..\\..\\ESCAPED.md",
            "a/../../../ESCAPED.md",
            "/etc/passwd",
            "C:/ESCAPED.md",
        ] {
            let tmp = tempfile::tempdir().expect("create tempdir");
            let skills_dir = tmp.path().join(".claude").join("skills");

            let mut registry = AgentSkillRegistry::from_embedded(&[]);
            registry.set_unvalidated_overrides(vec![ResolvedSkill {
                name: "evil".to_string(),
                files: bundle(&[("SKILL.md", "# evil\n"), (bad, "pwned\n")]),
                source: AgentSkillSource::Served,
            }]);

            let out = provision_fleet_skills_into(&skills_dir, &registry, None).expect("provision");
            assert_eq!(
                out.written, 0,
                "{bad:?}: a skill with a traversal path must be skipped ENTIRELY, \
                 not partially written"
            );
            assert!(
                matches!(
                    out.skipped.first().map(|s| &s.reason),
                    Some(crate::capability_manifest::SkipReason::Rejected(_))
                ),
                "{bad:?}: the refusal must be reported with a reason, got {:?}",
                out.skipped
            );
            // Not a spot check on one guessed location: nothing named
            // ESCAPED.md may exist ANYWHERE under the tempdir, whichever
            // direction the traversal took.
            let mut found = Vec::new();
            all_files_under(tmp.path(), &mut found);
            assert!(
                !found.iter().any(|p| p.ends_with("ESCAPED.md")),
                "{bad:?}: a file escaped the skill directory: {found:?}"
            );
            assert!(
                !skills_dir.join("evil").join(SKILL_MANIFEST).exists(),
                "{bad:?}: the good half of a bad bundle must not land either"
            );
        }
    }

    /// A skill whose NAME is a traversal is skipped too.
    #[test]
    fn the_provisioner_refuses_a_traversal_name_it_is_handed_directly() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");
        let mut registry = AgentSkillRegistry::from_embedded(&[]);
        registry.set_unvalidated_overrides(vec![ResolvedSkill {
            name: "../../evil".to_string(),
            files: bundle(&[("SKILL.md", "# evil\n")]),
            source: AgentSkillSource::Served,
        }]);
        let out = provision_fleet_skills_into(&skills_dir, &registry, None).expect("provision");
        assert_eq!(out.written, 0);
        assert!(!tmp.path().join("evil").exists());
    }

    /// Every file under `dir`, recursively — the sentinel sweep above.
    fn all_files_under(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => return,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                all_files_under(&path, out);
            } else {
                out.push(path);
            }
        }
    }

    // -- the executable bit --------------------------------------------------

    /// The mode account-supplied files are given carries no executable bit for
    /// any of owner, group or other. Expressible — and therefore asserted — on
    /// every platform, including the Windows boxes this fleet runs on where the
    /// end-to-end assertion below is compiled out.
    #[test]
    fn the_provisioned_file_mode_has_no_executable_bit() {
        assert_eq!(
            PROVISIONED_FILE_MODE & 0o111,
            0,
            "account-supplied files must never be executable: a `.sh` in this corpus is \
             run as `bash <path>`, and an exec bit would turn account-supplied text into \
             an account-supplied program"
        );
        assert_eq!(PROVISIONED_FILE_MODE, 0o644);
    }

    /// End to end on Unix: a script that arrived over the ACCOUNT layer is
    /// written non-executable, while the same filename coming out of the
    /// embedded tree keeps `0o755`. The difference is the whole rule — reviewed
    /// source in this repository may be a program; text a backend handed this
    /// device may not.
    #[cfg(unix)]
    #[test]
    fn a_served_script_is_not_executable_but_an_embedded_one_is() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("create tempdir");
        let skills_dir = tmp.path().join(".claude").join("skills");

        // The embedded floor alone.
        provision_fleet_skills_into(&skills_dir, &AgentSkillRegistry::new(), None)
            .expect("provision");
        let embedded_script = skills_dir.join("coord-revive").join("coord-revive.sh");
        let mode = std::fs::metadata(&embedded_script)
            .expect("the embedded helper script should be provisioned")
            .permissions()
            .mode();
        assert_ne!(
            mode & 0o111,
            0,
            "an EMBEDDED `.sh` keeps its executable bit (mode {mode:o})"
        );

        // The same skill, now served.
        let served = tempfile::tempdir().expect("create tempdir");
        let served_dir = served.path().join(".claude").join("skills");
        let registry = registry_with(vec![skill_unit(
            "coord-revive",
            bundle(&[
                ("SKILL.md", "# coord-revive\n"),
                ("coord-revive.sh", "#!/usr/bin/env bash\necho hi\n"),
            ]),
        )]);
        provision_fleet_skills_into(&served_dir, &registry, None).expect("provision");
        for rel in [SKILL_MANIFEST, "coord-revive.sh"] {
            let path = served_dir.join("coord-revive").join(rel);
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o111,
                0,
                "{rel} came from the account layer and must not be executable (mode {mode:o})"
            );
        }
    }
}
