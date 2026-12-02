//! Inbound `events.ci.settings_requested.<device_id>` — the owner reconfigures
//! this device's CI-node lane from qontinui-web (plan
//! `2026-08-07-runner-local-ci-parity-and-web-configuration`, Phase 4).
//!
//! The write path is: web `PUT /devenv/machines/{id}/ci-node` saves the desired
//! config on the machine row → coord `POST /devenv/ci-node-dispatch` proves the
//! device belongs to the caller's tenant and publishes the directive → THIS
//! module validates it again and persists it into `settings.json` through
//! [`crate::settings::update_ci_node_settings`], the one `ci_node` writer
//! (atomic write + parse-cache invalidation, under a process-wide write lock).
//! Validation runs INSIDE that writer's closure, against the on-disk section it
//! is about to replace, so a field the directive leaves to the device is
//! resolved from the same read it is written over. There is no second writer
//! and no poll.
//!
//! # Why this module re-validates everything coord already validated
//!
//! Because coord is not the security boundary for THIS machine — the machine is.
//! `repo_allowlist` decides which repositories' own `.qontinui/ci.toml` commands
//! this box will execute; `enabled` decides whether it executes any. A directive
//! is just JSON that arrived on a socket, and the runner has no way to prove
//! which surface authored it. So every rule the web form enforces and coord
//! re-enforces is enforced a THIRD time here, and this is the copy that matters:
//!
//! * **No wildcards, ever.** `*`, `?`, `[`, and the pseudo-slug `all` are
//!   refused outright. `CiNodeSettings::repo_allowlist`'s own contract is that
//!   allowlisting is a deliberate act, one repo at a time; a single accepted
//!   `"*"` would convert this device into a general-purpose execution host for
//!   any repo coord ever dispatches. Rejecting the whole directive (rather than
//!   dropping the offending entry) is deliberate: silently applying the safe
//!   subset of a payload someone tried to widen with is how a machine ends up
//!   in a state nobody chose.
//! * **`min_free_disk_gb ≥ 1`.** Zero DISABLES the disk guard, and this fleet
//!   has hit `os error 112` for real.
//! * **`enabled` is not special-cased.** A directive that fails validation
//!   turns nothing on — the previous settings stand, untouched.
//! * **`canonical_converge` is kept when absent.** It is the one key whose
//!   absence (or `null`) does not mean "the runner's default": it KEEPS the
//!   grant this device already holds, while an explicit `true` grants and an
//!   explicit `false` revokes. No producer stated the key, so "absent = false"
//!   made every web save revoke a grant the owner had set. Keeping cannot
//!   widen anything — the kept value is one this device already holds (plan
//!   `2026-11-28-a-coord-relayed-ci-node-directive-revokes-the-canonical-convergence-grant`,
//!   D1). The applied log line says which happened: `canonical_converge=<v>
//!   (kept|set)`.
//!
//! # When the change takes effect
//!
//! [`crate::settings::get_ci_node_settings`] re-reads the persisted document on
//! every call (behind an mtime/size-invalidated parse cache), and every consumer
//! calls it at the moment it needs the value. So:
//!
//! * `repo_allowlist`, `max_concurrent_builds`, `min_free_disk_gb` — read inside
//!   `admission::submit` per dispatch, so they govern the **next dispatch**. No
//!   restart, and no effect on a build already running (a build admitted under
//!   the old allowlist runs to completion; that is intended — revoking consent
//!   stops future work, it does not kill work in flight).
//! * `max_concurrent_builds` as ADVERTISED capacity — republished on the next
//!   fleet heartbeat/budget POST, not instantly.
//! * `enabled` — consulted by `admission::submit` per dispatch, so DISABLING is
//!   effective immediately for admission purposes.
//! * `canonical_converge` — read by the executor's canonical gate per dispatch,
//!   so a grant or revoke governs the **next dispatch**; a build already past
//!   that gate is not affected. A directive without the key changes nothing.

use serde::Deserialize;
use tracing::{info, warn};

use crate::settings::{CiNodeSettings, SettingsWrite};

/// Upper bound on `repo_allowlist` length (mirrors the web schema).
const MAX_ALLOWLIST_ENTRIES: usize = 100;
/// Longest single allowlist entry (mirrors the web schema).
const MAX_ALLOWLIST_ENTRY_LEN: usize = 200;
/// Concurrency bounds. A directive asking for 0 is a mistake, not a request to
/// idle — `admission` clamps 0 up to 1 anyway, so accepting it would persist a
/// number that lies about what the device does.
pub(crate) const MAX_CONCURRENT_BUILDS_MIN: u32 = 1;
pub(crate) const MAX_CONCURRENT_BUILDS_MAX: u32 = 64;
/// `min_free_disk_gb` bounds. **0 disables the guard** — see the module doc.
const MIN_FREE_DISK_GB_MIN: u64 = 1;
const MIN_FREE_DISK_GB_MAX: u64 = 100_000;

/// Wire shape of the settings directive. Unknown keys are tolerated (coord also
/// sends `machine_id` / `requested_at`, which are correlation aids, not
/// settings). Every settings key defaults to the RUNNER'S OWN default, except
/// `canonical_converge`, whose absence keeps the device's current grant (plan
/// `2026-11-28-a-coord-relayed-ci-node-directive-revokes-the-canonical-convergence-grant`,
/// D1). So a lean or truncated payload can narrow what this device will do, or
/// keep it, but never widen it.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CiSettingsDirective {
    #[serde(default)]
    pub enabled: bool,
    /// Absent or `null` = `None` = "use the host suggestion"
    /// (`ci_node::host_sizing::suggested_concurrent_builds`); `Some(n)` is an
    /// explicit override, validated to `1..=64`. Carried through to
    /// `CiNodeSettings` verbatim, so a directive can express either.
    #[serde(default)]
    pub max_concurrent_builds: Option<u32>,
    #[serde(default)]
    pub repo_allowlist: Vec<String>,
    #[serde(default = "default_min_free_disk_gb")]
    pub min_free_disk_gb: u64,
    /// May a dispatch converge this box's global toolchains toward canonical?
    ///
    /// `None` (the key absent, or `null`) KEEPS the grant this device already
    /// holds; `Some(true)` grants and `Some(false)` revokes. [`validate`]
    /// resolves `None` against the persisted settings it is handed.
    ///
    /// This one field is the exception to "a directive states the whole
    /// desired config". That contract assumed every producer states the field,
    /// and no producer did, so under "omitted = false" every routine save of
    /// the machine's CI-node config from qontinui-web REVOKED a grant the owner
    /// had set, as a side effect of an unrelated edit. Keeping on absence
    /// cannot widen anything, because the kept value is one this device
    /// already holds. It is the shape coord already chose for
    /// `CiNodeDirective.model_access`, a consent on the same struct. A remote
    /// `Some(true)` is accepted (plan D2): the same directive already sets
    /// `enabled` and `repo_allowlist`, which are at least as powerful. Plan
    /// `2026-11-28-a-coord-relayed-ci-node-directive-revokes-the-canonical-convergence-grant`.
    #[serde(default)]
    pub canonical_converge: Option<bool>,
    /// The web `devenv_machines.id` this config was saved against. Logged only
    /// — it is a correlation aid for the owner reading runner logs next to the
    /// dashboard, and grants nothing.
    #[serde(default)]
    pub machine_id: Option<String>,
}

fn default_min_free_disk_gb() -> u64 {
    20
}

/// Why a directive was refused. Typed so the tests assert the DECISION rather
/// than prose, and so the wildcard refusal keeps its own identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DirectiveRejection {
    /// A glob metacharacter, or the `all` pseudo-slug — "allow everything".
    Wildcard(String),
    EmptyEntry,
    EntryTooLong(usize),
    MalformedEntry(String),
    TooManyEntries(usize),
    ConcurrencyOutOfRange(u32),
    /// `min_free_disk_gb == 0` — turning the disk guard OFF.
    DiskGuardDisabled,
    DiskFloorOutOfRange(u64),
}

impl DirectiveRejection {
    /// One-line log reason. The runner has no reply channel for settings, so
    /// this ends up in `runner-tauri.log` and nowhere else.
    pub(crate) fn reason(&self) -> String {
        match self {
            Self::Wildcard(entry) => format!(
                "repo_allowlist entry {entry:?} is a wildcard / all-repos value; \
                 the allowlist has no allow-everything form"
            ),
            Self::EmptyEntry => "repo_allowlist contains an empty entry".to_string(),
            Self::EntryTooLong(len) => {
                format!("repo_allowlist entry of length {len} exceeds {MAX_ALLOWLIST_ENTRY_LEN}")
            }
            Self::MalformedEntry(entry) => {
                format!("repo_allowlist entry {entry:?} is not `owner/name` or a bare repo name")
            }
            Self::TooManyEntries(n) => {
                format!("repo_allowlist has {n} entries, above the {MAX_ALLOWLIST_ENTRIES} limit")
            }
            Self::ConcurrencyOutOfRange(v) => format!(
                "max_concurrent_builds {v} is outside \
                 {MAX_CONCURRENT_BUILDS_MIN}..={MAX_CONCURRENT_BUILDS_MAX}"
            ),
            Self::DiskGuardDisabled => format!(
                "min_free_disk_gb 0 would DISABLE the disk guard; the floor is \
                 {MIN_FREE_DISK_GB_MIN} GiB"
            ),
            Self::DiskFloorOutOfRange(v) => format!(
                "min_free_disk_gb {v} is outside {MIN_FREE_DISK_GB_MIN}..={MIN_FREE_DISK_GB_MAX}"
            ),
        }
    }
}

/// Does this entry try to name more than one repo? Glob metacharacters and the
/// `all` pseudo-slug, case-insensitively.
fn is_wildcard_entry(entry: &str) -> bool {
    entry.contains('*')
        || entry.contains('?')
        || entry.contains('[')
        || entry.eq_ignore_ascii_case("all")
}

/// `owner/name` or a bare repo name over `[A-Za-z0-9._-]`. Stricter than
/// [`super::repo_slug_is_safe`] (which permits arbitrary `/` nesting) because
/// an allowlist entry is compared against a coord slug or its basename — a
/// deeper path could never match one, so accepting it would only ever be a
/// silent no-op the owner mistook for a grant.
fn entry_charset_ok(entry: &str) -> bool {
    if entry.contains("..") {
        return false;
    }
    let mut segments = entry.split('/');
    let (Some(first), second, None) = (segments.next(), segments.next(), segments.next()) else {
        return false;
    };
    let segment_ok = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    segment_ok(first) && second.map(segment_ok).unwrap_or(true)
}

/// PURE validation: directive + the device's `current` CI-node settings → the
/// `CiNodeSettings` that would be persisted, or the first rejection. No
/// filesystem, no globals — this is the unit under test, and it is the
/// function that actually protects the machine.
///
/// `current` is read only to resolve a field the directive leaves to the
/// device (today `canonical_converge`, when the key is absent); every other
/// field comes from the directive alone. It is the whole struct rather than
/// one bool so a later field with the same keep-on-absence rule reuses it.
pub(crate) fn validate(
    directive: &CiSettingsDirective,
    current: &CiNodeSettings,
) -> Result<CiNodeSettings, DirectiveRejection> {
    if let Some(n) = directive.max_concurrent_builds {
        if !(MAX_CONCURRENT_BUILDS_MIN..=MAX_CONCURRENT_BUILDS_MAX).contains(&n) {
            return Err(DirectiveRejection::ConcurrencyOutOfRange(n));
        }
    }
    if directive.min_free_disk_gb == 0 {
        return Err(DirectiveRejection::DiskGuardDisabled);
    }
    if !(MIN_FREE_DISK_GB_MIN..=MIN_FREE_DISK_GB_MAX).contains(&directive.min_free_disk_gb) {
        return Err(DirectiveRejection::DiskFloorOutOfRange(
            directive.min_free_disk_gb,
        ));
    }
    if directive.repo_allowlist.len() > MAX_ALLOWLIST_ENTRIES {
        return Err(DirectiveRejection::TooManyEntries(
            directive.repo_allowlist.len(),
        ));
    }

    let mut allowlist: Vec<String> = Vec::with_capacity(directive.repo_allowlist.len());
    for raw in &directive.repo_allowlist {
        let entry = raw.trim();
        if entry.is_empty() {
            return Err(DirectiveRejection::EmptyEntry);
        }
        // Wildcard check FIRST, so `"*"` is refused as an attempt to allow
        // everything rather than as a charset typo.
        if is_wildcard_entry(entry) {
            return Err(DirectiveRejection::Wildcard(entry.to_string()));
        }
        if entry.len() > MAX_ALLOWLIST_ENTRY_LEN {
            return Err(DirectiveRejection::EntryTooLong(entry.len()));
        }
        if !entry_charset_ok(entry) {
            return Err(DirectiveRejection::MalformedEntry(entry.to_string()));
        }
        if !allowlist.iter().any(|e| e == entry) {
            allowlist.push(entry.to_string());
        }
    }

    Ok(CiNodeSettings {
        enabled: directive.enabled,
        // Verbatim: an explicit value is an operator override, and an absent
        // one hands the choice to the host suggestion.
        max_concurrent_builds: directive.max_concurrent_builds,
        repo_allowlist: allowlist,
        min_free_disk_gb: directive.min_free_disk_gb,
        // No range to check — it is a boolean grant. An ABSENT key keeps the
        // grant this device already holds (D1), so a directive that does not
        // mention it can neither revoke one nor invent one; only an explicit
        // value changes it. It stays un-settable from a repo: this struct is
        // only ever built from an owner-authored directive.
        canonical_converge: directive
            .canonical_converge
            .unwrap_or(current.canonical_converge),
    })
}

/// The body of `apply`'s "applied" log line. The owner's only evidence of an
/// apply is `runner-tauri.log`, so the convergence grant says whether the
/// directive SET it or the device KEPT its own.
fn applied_summary(settings: &CiNodeSettings, directive: &CiSettingsDirective) -> String {
    format!(
        "enabled={} repos={} concurrency={} min_free_disk_gb={} canonical_converge={} ({})",
        settings.enabled,
        settings.repo_allowlist.len(),
        settings
            .max_concurrent_builds
            .map_or_else(|| "suggested".to_string(), |n| n.to_string()),
        settings.min_free_disk_gb,
        settings.canonical_converge,
        if directive.canonical_converge.is_some() {
            "set"
        } else {
            "kept"
        },
    )
}

/// Validate, then persist. Called from the WS frame handler.
///
/// ONE compare-and-write: validation runs inside
/// [`crate::settings::update_ci_node_settings`]'s closure, against the RAW
/// on-disk `ci_node` section that closure is about to replace, under the
/// process-wide settings write lock (`SETTINGS_WRITE_LOCK`, taken by
/// `update_settings_if`). So an omitted `canonical_converge` keeps exactly the
/// grant that is persisted at the moment of the write — not a value read
/// earlier, or through the env-overlaid cached view — and the `(kept|set)`
/// label comes from that same read.
///
/// Never panics and never propagates: a refused or unpersistable directive
/// leaves the existing settings exactly as they were and logs why (a refusal
/// is [`SettingsWrite::Skip`] — nothing is written). There is no ack channel
/// back to coord — the owner's evidence is this log line plus the device's
/// subsequent behaviour, which the web surface is careful never to present as
/// a confirmed apply.
pub(crate) fn apply(directive: CiSettingsDirective) {
    let machine = directive.machine_id.clone();
    let outcome = crate::settings::update_ci_node_settings(|ci| match validate(&directive, ci) {
        Ok(settings) => {
            let summary = applied_summary(&settings, &directive);
            *ci = settings;
            SettingsWrite::Persist(Ok(summary))
        }
        Err(rejection) => SettingsWrite::Skip(Err(rejection)),
    });
    match outcome {
        Ok(Ok(summary)) => info!(
            "ci_node: applied settings directive (machine_id={machine:?}): {summary} \
             — persisted to settings.json; governs the next dispatch"
        ),
        Ok(Err(rejection)) => warn!(
            "ci_node: REFUSED settings directive (machine_id={machine:?}): {}",
            rejection.reason()
        ),
        Err(e) => warn!(
            "ci_node: settings directive could NOT be applied \
             (machine_id={machine:?}): {e} — previous settings still in force"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directive() -> CiSettingsDirective {
        CiSettingsDirective {
            enabled: true,
            max_concurrent_builds: Some(2),
            repo_allowlist: vec!["qontinui/qontinui-runner".to_string()],
            min_free_disk_gb: 20,
            canonical_converge: None,
            machine_id: None,
        }
    }

    /// The device's persisted CI-node settings, differing from the shipped
    /// default only in whether convergence is granted.
    fn current(canonical_converge: bool) -> CiNodeSettings {
        CiNodeSettings {
            canonical_converge,
            ..CiNodeSettings::default()
        }
    }

    /// `validate` on a device holding the shipped default settings — for the
    /// tests whose subject is a field `current` does not affect.
    fn validate_fresh(d: &CiSettingsDirective) -> Result<CiNodeSettings, DirectiveRejection> {
        validate(d, &CiNodeSettings::default())
    }

    /// Persist `ci` as this device's CI-node section (inside an
    /// `isolated_ambient` fixture, which starts with no settings file) and
    /// confirm the read-back. Seeds a default document through the plain
    /// whole-document `save_settings`, NOT the `ci_node` writer under test, so
    /// a defect in that writer cannot also corrupt the fixture it is judged by.
    fn seed(ci: CiNodeSettings) {
        let want = ci.canonical_converge;
        let mut doc = crate::settings::Settings::default();
        doc.ci_node = ci;
        crate::settings::save_settings(&doc).expect("seed the device's settings");
        assert_eq!(
            crate::settings::get_ci_node_settings().canonical_converge,
            want
        );
    }

    /// A directive as today's producers send it: every settings key but the
    /// convergence grant. Deserialized from JSON on purpose — the serde
    /// default is part of what is under test, not just the struct literal.
    fn lean_directive() -> CiSettingsDirective {
        let d: CiSettingsDirective = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "max_concurrent_builds": 1,
            "repo_allowlist": ["qontinui/qontinui-runner"],
            "min_free_disk_gb": 20,
        }))
        .expect("a directive without the field must still parse");
        // No assertion on the parsed field here: this helper feeds the
        // arming test, which must also build against the base where the
        // field is a plain `bool`. `omitted_keys_default_fail_closed` pins the
        // `None`.
        d
    }

    /// (a) THE defect: a device the owner granted convergence to keeps it
    /// through a directive that does not mention the field. Under the old
    /// "omitted = false" rule every routine save from qontinui-web revoked it.
    #[test]
    fn an_omitted_convergence_grant_keeps_a_granted_device_granted() {
        let settings = validate(&lean_directive(), &current(true)).expect("otherwise valid");
        assert!(
            settings.canonical_converge,
            "a directive silent on the grant must not revoke it"
        );
    }

    /// (b) …and keeping is not granting: a device without the grant stays
    /// without it, so a lean payload can never widen what this box will do.
    #[test]
    fn an_omitted_convergence_grant_keeps_an_ungranted_device_ungranted() {
        let settings = validate(&lean_directive(), &current(false)).expect("otherwise valid");
        assert!(
            !settings.canonical_converge,
            "an absent grant must never persist as a granted one"
        );
    }

    /// (c) An explicit `false` still revokes a current grant — keeping on
    /// absence must not cost the owner the ability to turn it off remotely.
    #[test]
    fn an_explicit_revoke_overrides_a_current_grant() {
        let d: CiSettingsDirective = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "repo_allowlist": ["qontinui/qontinui-runner"],
            "canonical_converge": false,
        }))
        .expect("parses");
        assert_eq!(d.canonical_converge, Some(false));
        assert!(
            !validate(&d, &current(true))
                .expect("otherwise valid")
                .canonical_converge,
            "an explicit false must revoke"
        );
    }

    /// An explicit JSON `null` reads as absent, so it KEEPS a current grant —
    /// a producer serializing an unset `Option` as `null` must not revoke.
    #[test]
    fn an_explicit_null_convergence_grant_keeps_a_current_grant() {
        let d: CiSettingsDirective = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "repo_allowlist": ["qontinui/qontinui-runner"],
            "canonical_converge": null,
        }))
        .expect("parses");
        assert_eq!(d.canonical_converge, None, "null is absent");
        assert!(
            validate(&d, &current(true))
                .expect("otherwise valid")
                .canonical_converge,
            "a null grant must not revoke"
        );
    }

    /// (d) …and an explicit grant survives validation onto a device that does
    /// not hold it yet, or the owner's web toggle would be a no-op (plan D2:
    /// a remote directive may grant as well as revoke).
    #[test]
    fn an_explicit_convergence_grant_is_carried_through() {
        let d = CiSettingsDirective {
            canonical_converge: Some(true),
            ..directive()
        };
        assert!(
            validate(&d, &current(false))
                .expect("otherwise valid")
                .canonical_converge
        );
    }

    /// The owner's only evidence of an apply is `runner-tauri.log`, so the
    /// applied line names the grant's value AND whether the directive set it
    /// or the device kept its own.
    #[test]
    fn the_applied_line_says_whether_the_grant_was_kept_or_set() {
        let lean = lean_directive();
        let kept = validate(&lean, &current(true)).unwrap();
        let line = applied_summary(&kept, &lean);
        assert!(line.ends_with("canonical_converge=true (kept)"), "{line}");

        let revoke = CiSettingsDirective {
            canonical_converge: Some(false),
            ..directive()
        };
        let set = validate(&revoke, &current(true)).unwrap();
        let line = applied_summary(&set, &revoke);
        assert!(line.ends_with("canonical_converge=false (set)"), "{line}");
    }

    /// The arming path end to end, through `apply` — the entry point the
    /// `settings_requested` frame handler calls: a device whose persisted
    /// settings grant convergence receives a directive without the key, the
    /// directive IS applied, and the grant is still there afterwards.
    #[test]
    fn apply_keeps_a_persisted_grant_through_a_directive_that_omits_it() {
        let _amb = crate::test_env::isolated_ambient();
        seed(current(true));

        apply(lean_directive());

        let after = crate::settings::get_ci_node_settings();
        // The directive was persisted, not refused — without these a kept
        // grant could just be a write that never happened.
        assert!(after.enabled, "the directive must have been applied");
        assert_eq!(after.repo_allowlist, vec!["qontinui/qontinui-runner"]);
        assert_eq!(after.max_concurrent_builds, Some(1));
        assert!(
            after.canonical_converge,
            "applying a directive silent on the grant must not revoke it"
        );
    }

    /// The revoke end to end, through `apply`: a device whose persisted
    /// settings grant convergence receives an explicit `false`, and the grant
    /// is gone afterwards — keeping on absence did not cost the owner the
    /// remote off switch.
    #[test]
    fn apply_revokes_a_persisted_grant_on_an_explicit_false() {
        let _amb = crate::test_env::isolated_ambient();
        seed(current(true));

        let d: CiSettingsDirective = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "repo_allowlist": ["qontinui/qontinui-runner"],
            "canonical_converge": false,
        }))
        .expect("parses");
        apply(d);

        let after = crate::settings::get_ci_node_settings();
        assert!(after.enabled, "the directive must have been applied");
        assert!(
            !after.canonical_converge,
            "an explicit false must revoke the persisted grant"
        );
    }

    /// A refused directive writes NOTHING through `apply`: the persisted grant
    /// and every other field stand exactly as they were.
    #[test]
    fn apply_of_a_refused_directive_leaves_the_persisted_section_untouched() {
        let _amb = crate::test_env::isolated_ambient();
        seed(current(true));
        let before = crate::settings::get_ci_node_settings();

        let mut d = directive();
        d.canonical_converge = Some(false);
        d.repo_allowlist = vec!["*".to_string()];
        apply(d);

        assert_eq!(crate::settings::get_ci_node_settings(), before);
    }

    /// The pinned wire contract coord publishes, including the two correlation
    /// keys that are NOT settings.
    #[test]
    fn directive_parses_coord_wire_contract() {
        let d: CiSettingsDirective = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "max_concurrent_builds": 3,
            "repo_allowlist": ["qontinui/qontinui-runner", "qontinui-coord"],
            "min_free_disk_gb": 25,
            "machine_id": "3f2b1c00-0000-4000-8000-000000000001",
            "requested_at": "2026-08-07T12:00:00Z",
        }))
        .expect("coord's pinned payload must parse");
        assert!(d.enabled);
        assert_eq!(d.max_concurrent_builds, Some(3));
        assert_eq!(validate_fresh(&d).unwrap().max_concurrent_builds, Some(3));
        assert_eq!(d.repo_allowlist.len(), 2);
        assert_eq!(d.min_free_disk_gb, 25);
        assert_eq!(
            d.machine_id.as_deref(),
            Some("3f2b1c00-0000-4000-8000-000000000001")
        );
    }

    /// Every omitted key falls back to the runner's own default, except the
    /// convergence grant, which keeps the device's current one (D1). Every one
    /// of those outcomes is the SAFE direction — a truncated or hostile-lean
    /// payload can only narrow this device's exposure or keep it, never widen
    /// it.
    #[test]
    fn omitted_keys_default_fail_closed() {
        let d: CiSettingsDirective =
            serde_json::from_value(serde_json::json!({})).expect("empty object parses");
        assert!(!d.enabled, "missing `enabled` must mean OFF");
        assert!(
            d.repo_allowlist.is_empty(),
            "missing allowlist must allow nothing"
        );
        assert_eq!(
            d.max_concurrent_builds, None,
            "missing concurrency must mean 'use the host suggestion'"
        );
        assert_eq!(d.min_free_disk_gb, 20);
        assert_eq!(d.canonical_converge, None, "missing grant must mean KEEP");

        // And on a device holding the shipped default, the resulting settings
        // equal that inert default exactly.
        assert_eq!(
            validate(&d, &CiNodeSettings::default()).unwrap(),
            CiNodeSettings::default()
        );
    }

    /// THE allowlist boundary: no wildcard, in any spelling, from any surface.
    /// The web form refuses these too — this test exists because the runner is
    /// not allowed to rely on that.
    #[test]
    fn wildcard_and_all_repos_entries_are_refused() {
        for bad in [
            "*",
            "qontinui/*",
            "*/runner",
            "**",
            "qontinui-run?er",
            "qontinui/[a-z]*",
            "all",
            "ALL",
            "All",
        ] {
            let mut d = directive();
            d.repo_allowlist = vec![bad.to_string()];
            assert_eq!(
                validate_fresh(&d).unwrap_err(),
                DirectiveRejection::Wildcard(bad.to_string()),
                "{bad:?} must be refused as a wildcard"
            );
        }
    }

    /// A wildcard anywhere in the list poisons the WHOLE directive — the safe
    /// subset is NOT silently applied.
    #[test]
    fn a_single_wildcard_rejects_the_entire_directive() {
        let mut d = directive();
        d.repo_allowlist = vec![
            "qontinui/qontinui-runner".to_string(),
            "*".to_string(),
            "qontinui/qontinui-coord".to_string(),
        ];
        assert!(matches!(
            validate_fresh(&d).unwrap_err(),
            DirectiveRejection::Wildcard(_)
        ));
    }

    /// 0 disables the disk guard; 1 is the floor and is accepted. The rule is
    /// "≥ 1", not "≥ the 20 GiB default".
    #[test]
    fn min_free_disk_gb_must_stay_at_least_one() {
        let mut d = directive();
        d.min_free_disk_gb = 0;
        assert_eq!(
            validate_fresh(&d).unwrap_err(),
            DirectiveRejection::DiskGuardDisabled
        );

        d.min_free_disk_gb = 1;
        assert_eq!(validate_fresh(&d).unwrap().min_free_disk_gb, 1);

        d.min_free_disk_gb = MIN_FREE_DISK_GB_MAX + 1;
        assert_eq!(
            validate_fresh(&d).unwrap_err(),
            DirectiveRejection::DiskFloorOutOfRange(MIN_FREE_DISK_GB_MAX + 1)
        );
    }

    #[test]
    fn concurrency_bounds_are_enforced() {
        let mut d = directive();
        d.max_concurrent_builds = Some(0);
        assert_eq!(
            validate_fresh(&d).unwrap_err(),
            DirectiveRejection::ConcurrencyOutOfRange(0)
        );
        d.max_concurrent_builds = Some(MAX_CONCURRENT_BUILDS_MAX + 1);
        assert_eq!(
            validate_fresh(&d).unwrap_err(),
            DirectiveRejection::ConcurrencyOutOfRange(MAX_CONCURRENT_BUILDS_MAX + 1)
        );
        d.max_concurrent_builds = Some(MAX_CONCURRENT_BUILDS_MAX);
        assert!(validate_fresh(&d).is_ok());
        d.max_concurrent_builds = None;
        assert_eq!(validate_fresh(&d).unwrap().max_concurrent_builds, None);
    }

    /// Plan 2026-09-22-ci-capacity-...: a directive can say "use the host
    /// suggestion" (absent or `null`) as well as an explicit value, and
    /// out-of-range explicit values are still refused.
    #[test]
    fn concurrency_wire_forms() {
        let parse = |v: serde_json::Value| -> CiSettingsDirective {
            serde_json::from_value(v).expect("must parse")
        };
        assert_eq!(parse(serde_json::json!({})).max_concurrent_builds, None);
        let null = parse(serde_json::json!({"max_concurrent_builds": null}));
        assert_eq!(null.max_concurrent_builds, None);
        assert_eq!(validate_fresh(&null).unwrap().max_concurrent_builds, None);
        let three = parse(serde_json::json!({"max_concurrent_builds": 3}));
        assert_eq!(
            validate_fresh(&three).unwrap().max_concurrent_builds,
            Some(3)
        );
        for bad in [0u32, 65] {
            let d = parse(serde_json::json!({"max_concurrent_builds": bad}));
            assert_eq!(
                validate_fresh(&d).unwrap_err(),
                DirectiveRejection::ConcurrencyOutOfRange(bad)
            );
        }
    }

    #[test]
    fn malformed_entries_are_refused() {
        for bad in [
            "owner/../secret",
            "owner/name/extra",
            "has space",
            "/leading",
            "trailing/",
            "https://github.com/o/n",
            "owner\\name",
        ] {
            let mut d = directive();
            d.repo_allowlist = vec![bad.to_string()];
            assert!(
                matches!(
                    validate_fresh(&d).unwrap_err(),
                    DirectiveRejection::MalformedEntry(_)
                ),
                "{bad:?} must be refused as malformed"
            );
        }

        let mut d = directive();
        d.repo_allowlist = vec!["   ".to_string()];
        assert_eq!(
            validate_fresh(&d).unwrap_err(),
            DirectiveRejection::EmptyEntry
        );

        d.repo_allowlist = vec!["x".repeat(MAX_ALLOWLIST_ENTRY_LEN + 1)];
        assert_eq!(
            validate_fresh(&d).unwrap_err(),
            DirectiveRejection::EntryTooLong(MAX_ALLOWLIST_ENTRY_LEN + 1)
        );

        d.repo_allowlist = (0..=MAX_ALLOWLIST_ENTRIES)
            .map(|i| format!("r{i}"))
            .collect();
        assert_eq!(
            validate_fresh(&d).unwrap_err(),
            DirectiveRejection::TooManyEntries(MAX_ALLOWLIST_ENTRIES + 1)
        );
    }

    /// Accepted entries are trimmed and de-duplicated with order preserved, and
    /// the result is exactly what `admission::repo_allowed` matches against
    /// (full slug OR bare basename).
    #[test]
    fn accepted_entries_are_normalized_and_match_admission() {
        let mut d = directive();
        d.repo_allowlist = vec![
            "  qontinui/qontinui-runner ".to_string(),
            "qontinui-coord".to_string(),
            "qontinui/qontinui-runner".to_string(),
        ];
        let settings = validate_fresh(&d).unwrap();
        assert_eq!(
            settings.repo_allowlist,
            vec!["qontinui/qontinui-runner", "qontinui-coord"]
        );
        assert!(super::super::admission::repo_allowed(
            &settings.repo_allowlist,
            "qontinui/qontinui-runner"
        ));
        assert!(super::super::admission::repo_allowed(
            &settings.repo_allowlist,
            "qontinui/qontinui-coord"
        ));
        assert!(!super::super::admission::repo_allowed(
            &settings.repo_allowlist,
            "someone-else/private"
        ));
    }

    /// A refused directive must leave the machine's posture alone: `validate`
    /// returns `Err` and yields NO settings to persist, so `apply` cannot write
    /// a partial or widened document.
    #[test]
    fn a_refused_directive_yields_no_settings() {
        let mut d = directive();
        d.enabled = true;
        d.repo_allowlist = vec!["*".to_string()];
        assert!(
            validate_fresh(&d).is_err(),
            "no CiNodeSettings may be produced from a wildcard directive"
        );
    }
}
