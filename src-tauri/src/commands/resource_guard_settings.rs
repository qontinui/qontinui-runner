//! Resource-guard settings commands (plan
//! `2026-08-07-runner-resource-guard-and-session-protection.md`, Part B item 2).
//!
//! Backs the `Settings > Resource Guard` panel. Two settings groups, one
//! module, on purpose: the panel edits BOTH the live-session floors
//! ([`settings::SessionGuardSettings`]) and the CI-node floors
//! ([`settings::CiNodeSettings`]), because they are the two resource lanes on
//! this machine and an operator raising one almost always wants to see the
//! other. `ci_node` had no Settings UI at all before this panel — its own doc
//! comment described it as hand-edited JSON — and the plan is explicit that
//! shipping the first resource-lane panel while leaving a second hand-edited
//! surface behind is the wrong trade.
//!
//! The same argument is why [`save_session_guard_settings`] now writes all FOUR
//! session-guard limits. `2026-08-30-load-aware-spawn-admission-control` gave
//! that group a second lane — two OS-thread CEILINGS — and every CRITICAL
//! refusal, on either lane, ends with "The limits live in Settings > Resource
//! Guard" (`resource_guard::critical_refusal`). While this command took only the
//! two byte floors that sentence was FALSE for a thread-lane refusal: an
//! operator refused at 412 threads opened the panel, found two GiB fields, and
//! could respond only by disabling the whole guard (killing the memory lane
//! too) or by hand-editing `settings.json` — the second hand-edited surface the
//! paragraph above rejects, reintroduced by the lane that was added later.
//!
//! Shape mirrors `commands/lock_yield_policy_settings.rs`: a `get_`/`save_`
//! pair per group, each `#[tauri::command]` delegating to an `_impl` that
//! returns [`AppError`], plus a `plugin()` for parity. See `settings.rs` for
//! the on-disk schema and for why both writers go through `update_settings`.
//!
//! **These commands are writers, not gates.** The one invariant that would be
//! silently corrupting — a critical floor above the warn floor, which would fire
//! the heavier verdict first — is rejected here rather than persisted, because
//! there is no later reader that could distinguish "operator meant it" from
//! "operator transposed two fields".

use crate::error::AppError;
use crate::settings::{self, CiNodeSettings, SessionGuardSettings};
use anyhow::Result;
use tauri::plugin::{Builder as PluginBuilder, TauriPlugin};
use tauri::Runtime;
use tracing::info;

use super::CommandResponse;

// ---------------------------------------------------------------------------
// Validation (pure — the same shape `ci_node::settings_directive::validate`
// uses, so the rules can be tested without a settings file on disk)
// ---------------------------------------------------------------------------

/// `true` when the two session-guard floors are transposed.
///
/// A warn is the LIGHTER verdict and must therefore fire first, which means it
/// has to be the HIGHER floor. Equal floors are legal — "warn and block at the
/// same point" is a blunt but coherent operator choice.
fn session_floors_are_inverted(warn_bytes: u64, critical_bytes: u64) -> bool {
    critical_bytes > warn_bytes
}

/// `true` when the two session-guard thread ceilings are transposed.
///
/// **The MIRROR of [`session_floors_are_inverted`], not a copy of it.** On the
/// memory lane the limits are FLOORS, so the lighter verdict needs the HIGHER
/// number and `critical > warn` is the transposition. On the thread lane they
/// are CEILINGS: higher is worse, so the lighter verdict needs the LOWER number
/// and the transposition is `critical < warn`. Copying the byte comparison here
/// would accept exactly the pair that deletes the warn band — the invariant
/// `resource_guard::coerce_ceiling_ladder` has to repair when it arrives through
/// the fleet term, and which the local writer must simply refuse.
///
/// Equal ceilings are legal, exactly as equal floors are: "warn and block at the
/// same point" is a blunt but coherent operator choice.
///
/// Takes the operator's OPTIONAL overrides: a pair is only transposed when the
/// operator stated both halves. With one half unset its effective partner is
/// the machine default, which moves with the box — a pair that is fine today
/// can invert on a busier day — so that case is the fold's to coerce
/// (`resource_guard::coerce_ceiling_ladder`, logged on the transition) rather
/// than the writer's to refuse.
fn thread_ceilings_are_inverted(
    warn_threads: Option<usize>,
    critical_threads: Option<usize>,
) -> bool {
    matches!((warn_threads, critical_threads), (Some(w), Some(c)) if c < w)
}

/// The first stated thread ceiling above
/// [`crate::resource_guard::THREAD_CEILING_ABS_MAX`], if any.
///
/// Refused rather than stored: the fold would cut it to the bound anyway, and a
/// saved number the guard silently does not enforce is exactly the D3 defect
/// of plan `2026-10-01-runner-thread-ceilings-ignore-the-machine-and-the-guard-
/// dialog-says-low-memory` — a value above the old 400 was saved and then
/// discarded by the `min`, with nothing said. Until that plan this check did
/// not exist because nothing above 400 could take effect; now an operator
/// value can loosen, so the bound has to be stated where it is written.
fn thread_ceiling_above_bound(
    warn_threads: Option<usize>,
    critical_threads: Option<usize>,
) -> Option<usize> {
    [warn_threads, critical_threads]
        .into_iter()
        .flatten()
        .find(|&n| n > crate::resource_guard::THREAD_CEILING_ABS_MAX)
}

/// `true` when an allowlist entry is a wildcard.
///
/// Refused locally for the same reason `ci_node::settings_directive` refuses it
/// remotely: it turns an opt-in list into "build anything this machine is
/// handed". A UI that can write what the remote door rejects is how a validated
/// field stops being validated.
fn allowlist_has_wildcard(repo_allowlist: &[String]) -> bool {
    repo_allowlist.iter().any(|r| r.trim() == "*")
}

// ---------------------------------------------------------------------------
// Session guard (live-session protection floors)
// ---------------------------------------------------------------------------

/// Internal implementation of [`get_session_guard_settings`].
///
/// The response is the persisted [`SessionGuardSettings`] — the two thread
/// fields `null` when the operator left them on the machine default — plus one
/// read-only key, `thread_ceilings`: the ceilings the guard ENFORCES right now
/// and the term that decided each
/// (`resource_guard::EffectiveThreadCeilings::to_json`, the same projection
/// `/health` serves as `threadCeilings`). The panel renders that instead of
/// re-deriving the fold in TypeScript: the TS mirror it replaces had already
/// drifted from the Rust fold (it never knew the machine shift), and a second
/// copy of a fold is how the panel and the guard end up disagreeing. It is never
/// written back — the save command takes the settings fields by name.
fn get_session_guard_settings_impl() -> Result<CommandResponse, AppError> {
    info!("Getting session-guard settings");

    let guard = settings::get_session_guard_settings();
    let mut data = serde_json::to_value(&guard)?;
    if let Some(obj) = data.as_object_mut() {
        obj.insert(
            "thread_ceilings".to_string(),
            crate::resource_guard::effective_thread_ceilings(&guard).to_json(guard.enabled),
        );
        // `Settings.report_pressure_stops` — a top-level setting, shown on this
        // panel because it reports this guard's refusals. `null` = the settings
        // file could not be read (UNKNOWN), never a default `true`.
        obj.insert(
            "report_pressure_stops".to_string(),
            serde_json::json!(settings::get_report_pressure_stops()),
        );
    }

    Ok(CommandResponse {
        success: true,
        message: Some("Session-guard settings retrieved".to_string()),
        data: Some(data),
    })
}

/// Get the current live-session protection floors.
#[tauri::command]
pub fn get_session_guard_settings() -> Result<CommandResponse, String> {
    get_session_guard_settings_impl().map_err(String::from)
}

/// Internal implementation of [`save_session_guard_settings`].
fn save_session_guard_settings_impl(
    enabled: bool,
    warn_free_commit_bytes: u64,
    critical_free_commit_bytes: u64,
    warn_thread_count: Option<usize>,
    critical_thread_count: Option<usize>,
    report_pressure_stops: Option<bool>,
) -> Result<CommandResponse, AppError> {
    info!(
        "Saving session-guard settings: enabled={}, warn_free_commit_bytes={}, \
         critical_free_commit_bytes={}, warn_thread_count={:?}, critical_thread_count={:?} \
         (None = machine default)",
        enabled,
        warn_free_commit_bytes,
        critical_free_commit_bytes,
        warn_thread_count,
        critical_thread_count
    );

    // The ladder's ordering is the whole design (see `SessionGuardSettings`):
    // persisting the inverse would leave a machine whose spawns are blocked
    // before they are ever warned about.
    if session_floors_are_inverted(warn_free_commit_bytes, critical_free_commit_bytes) {
        return Err(AppError::ConfigError(format!(
            "critical floor ({critical_free_commit_bytes} bytes) must not exceed the warn floor \
             ({warn_free_commit_bytes} bytes) — a warn is the lighter verdict and must fire first"
        )));
    }

    // The ceiling ladder, mirrored. `critical >= warn` here rather than
    // `critical <= warn`: on a ceiling lane the lighter verdict is the LOWER
    // number. Refused for the identical reason — with the pair transposed,
    // `evaluate_threads` (which tests critical first) turns every reading above
    // the critical ceiling into a refusal and the warn band between the two
    // ceases to exist, on eight unattended seams at once.
    if let (true, Some(warn), Some(critical)) = (
        thread_ceilings_are_inverted(warn_thread_count, critical_thread_count),
        warn_thread_count,
        critical_thread_count,
    ) {
        return Err(AppError::ConfigError(format!(
            "critical thread ceiling ({critical}) must not sit below the warn ceiling ({warn}) \
             — a warn is the lighter verdict and must fire first, and on a CEILING that means \
             the lower number"
        )));
    }
    if let Some(n) = thread_ceiling_above_bound(warn_thread_count, critical_thread_count) {
        return Err(AppError::ConfigError(format!(
            "thread ceiling {n} is above the {} bound — four times tokio's 512-slot blocking \
             pool, past which a ceiling could not fire before the pool it protects was \
             exhausted. Leave the field on the machine default to let the runner size it.",
            crate::resource_guard::THREAD_CEILING_ABS_MAX
        )));
    }

    // The `..existing` struct-update this used to carry is GONE, and its
    // disappearance is the point rather than an oversight.
    //
    // It existed because the form was a strict subset of the struct: while this
    // command took three arguments and `SessionGuardSettings` held five fields,
    // rebuilding the whole struct would have silently reset an operator's
    // hand-edited `critical_thread_count` the next time anyone touched a GiB
    // field — with nothing logged and no error. The rule it enforced stands
    // verbatim: **a save must never author a field it was not given.**
    //
    // The form now gives every field, so the read-back had no effect left to
    // have (clippy says so too) and reading settings off disk to discard them is
    // work, not safety. What replaces it is stronger: an exhaustive struct
    // literal means a SIXTH field added tomorrow is a compile error here, which
    // forces whoever adds it to decide — carry it through, or expose it — rather
    // than letting `..existing` answer silently on their behalf.
    let guard = SessionGuardSettings {
        warn_free_commit_bytes,
        critical_free_commit_bytes,
        warn_thread_count,
        critical_thread_count,
        enabled,
    };
    settings::save_session_guard_settings(guard).map_err(AppError::ConfigError)?;
    // Absent leaves the stored value alone: a caller that predates the toggle
    // must not reset it.
    if let Some(report) = report_pressure_stops {
        settings::save_report_pressure_stops(report).map_err(AppError::ConfigError)?;
    }

    Ok(CommandResponse {
        success: true,
        message: Some("Session-guard settings saved".to_string()),
        data: None,
    })
}

/// Save the live-session protection limits — **both lanes**: the two free-commit
/// floors and the two OS-thread ceilings.
///
/// Both ladders are validated before anything is written, each in its own
/// direction ([`session_floors_are_inverted`], [`thread_ceilings_are_inverted`]),
/// and either inversion refuses the whole save. One master `enabled` switch
/// covers both lanes, exactly as
/// [`settings::SessionGuardSettings::enabled`] documents.
///
/// The two thread ceilings are OPTIONAL: `null` hands the choice to the
/// machine default (`resource_guard::merge_thread_ceilings`), a number
/// replaces it in either direction, bounded at
/// `resource_guard::THREAD_CEILING_ABS_MAX`. A number EQUAL to the old shipped
/// default (256 warn / 400 critical) is stored but reads back as the machine
/// default — the load migration `SessionGuardSettings::warn_thread_count`
/// documents.
#[tauri::command]
pub fn save_session_guard_settings(
    enabled: bool,
    warn_free_commit_bytes: u64,
    critical_free_commit_bytes: u64,
    warn_thread_count: Option<usize>,
    critical_thread_count: Option<usize>,
    report_pressure_stops: Option<bool>,
) -> Result<CommandResponse, String> {
    save_session_guard_settings_impl(
        enabled,
        warn_free_commit_bytes,
        critical_free_commit_bytes,
        warn_thread_count,
        critical_thread_count,
        report_pressure_stops,
    )
    .map_err(String::from)
}

// ---------------------------------------------------------------------------
// CI node (the other resource lane on this machine)
// ---------------------------------------------------------------------------

/// The host-derived capacity suggestion the panel shows beside the
/// `max_concurrent_builds` control (plan
/// `2026-09-22-ci-capacity-is-hand-typed-...`, Phase 2): what an unset value
/// resolves to on this host, the two host terms it was derived from, and which
/// of them binds — so a value above it can be warned about by name.
fn host_suggestion_json(cap: crate::ci_node::host_sizing::HostCapacity) -> serde_json::Value {
    let (suggested, limiting_term) = crate::ci_node::host_sizing::suggestion_with_limit(cap);
    // What an unset value resolves to NOW (plan 2026-11-05 Phase 7): the
    // capacity model's Lane B total when it answers, else the static
    // suggestion above — labelled, with why the model did not answer. Read
    // even when the node is off or capped explicitly, deliberately: the panel
    // shows what clearing the cap WOULD give. It shares the D9 record with
    // the periodic reads, which logs an answer only when it changes, so an
    // open adds a line only when it reads a different answer.
    let (effective, source) = crate::ci_node::host_sizing::suggested_concurrent_builds_now(cap);
    let effective = match &source {
        crate::ci_node::host_sizing::ConcurrencySource::Model {
            running_at_sample,
            slots_c1,
            static_partition,
        } => serde_json::json!({
            "count": effective,
            "source": source.label(),
            "running_at_sample": running_at_sample,
            "slots_c1": slots_c1,
            "static_partition": static_partition,
        }),
        crate::ci_node::host_sizing::ConcurrencySource::Static { reason } => serde_json::json!({
            "count": effective,
            "source": source.label(),
            "unknown_reason": reason,
        }),
    };
    serde_json::json!({
        "suggested": suggested,
        "cpus": cap.cpus,
        "mem_gib": cap.mem_bytes.map(|b| b / (1024 * 1024 * 1024)),
        "limiting_term": limiting_term,
        // What an UNSET value resolves to now — not the node's cap when an
        // explicit `max_concurrent_builds` is set.
        "unset_resolves_to": effective,
    })
}

/// Internal implementation of [`get_ci_node_settings`].
///
/// The response is the persisted [`CiNodeSettings`] plus one read-only key,
/// `host_suggestion` (see [`host_suggestion_json`]). It is never written back:
/// the save command takes the settings fields by name.
fn get_ci_node_settings_impl() -> Result<CommandResponse, AppError> {
    info!("Getting CI-node settings");

    let ci_node = settings::get_ci_node_settings();
    let mut data = serde_json::to_value(&ci_node)?;
    if let Some(obj) = data.as_object_mut() {
        obj.insert(
            "host_suggestion".to_string(),
            host_suggestion_json(crate::ci_node::host_sizing::probe()),
        );
    }

    Ok(CommandResponse {
        success: true,
        message: Some("CI-node settings retrieved".to_string()),
        data: Some(data),
    })
}

/// Get the current CI-node admission floors.
#[tauri::command]
pub fn get_ci_node_settings() -> Result<CommandResponse, String> {
    get_ci_node_settings_impl().map_err(String::from)
}

/// Internal implementation of [`save_ci_node_settings`].
pub(crate) fn save_ci_node_settings_impl(
    enabled: bool,
    max_concurrent_builds: Option<u32>,
    repo_allowlist: Vec<String>,
    min_free_disk_gb: u64,
    expected_last_directive_id: Option<String>,
) -> Result<CommandResponse, AppError> {
    info!(
        "Saving CI-node settings: enabled={}, max_concurrent_builds={:?} (None = host suggestion), \
         repo_allowlist={:?}, min_free_disk_gb={}",
        enabled, max_concurrent_builds, repo_allowlist, min_free_disk_gb
    );

    // An explicit value must sit in the range the remote door accepts
    // (`ci_node::settings_directive`); `None` hands the choice to the host
    // suggestion and needs no check.
    if let Some(n) = max_concurrent_builds {
        use crate::ci_node::settings_directive::{
            MAX_CONCURRENT_BUILDS_MAX, MAX_CONCURRENT_BUILDS_MIN,
        };
        if !(MAX_CONCURRENT_BUILDS_MIN..=MAX_CONCURRENT_BUILDS_MAX).contains(&n) {
            return Err(AppError::ConfigError(format!(
                "max concurrent builds {n} is outside \
                 {MAX_CONCURRENT_BUILDS_MIN}..={MAX_CONCURRENT_BUILDS_MAX} — the same range \
                 ci_node::settings_directive accepts remotely"
            )));
        }
    }

    // The same two values coord's remote configuration door refuses (see
    // `ci_node::settings_directive`): a wildcard allowlist, and a zero disk
    // floor that disables the guard it names. The local door must not be the
    // looser of the two.
    if allowlist_has_wildcard(&repo_allowlist) {
        return Err(AppError::ConfigError(
            "repo allowlist must name repos explicitly — '*' is refused here for the same \
             reason ci_node::settings_directive refuses it remotely"
                .to_string(),
        ));
    }
    if min_free_disk_gb == 0 {
        return Err(AppError::ConfigError(
            "minimum free disk must be > 0 GiB — a 0 floor disables the guard rather than \
             relaxing it (this box has hit os error 112)"
                .to_string(),
        ));
    }

    let expected = match expected_last_directive_id.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(raw) => Some(uuid::Uuid::parse_str(raw).map_err(|e| {
            AppError::ConfigError(format!(
                "expected_last_directive_id {raw:?} is not a UUID: {e}"
            ))
        })?),
    };
    let repo_allowlist: Vec<String> = repo_allowlist
        .into_iter()
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .collect();
    // Under the process-wide `SETTINGS_WRITE_LOCK`, in ONE closure over the on-disk
    // document (plan `2026-11-22-ci-node-directive-replays-on-connect`, D2):
    // the coord directive's compare-and-write and this stamp cannot interleave
    // in the backend's read-to-write window.
    //
    // That lock does not cover the PANEL's read, which happened when it
    // mounted: a directive applied while the panel was open would be reverted
    // by a Save that resubmits the values loaded before it. So the panel sends
    // the `last_directive_id` it loaded, and a save whose id no longer matches
    // the document is refused unwritten, telling the owner to reload.
    let edited_at = chrono::Utc::now();
    settings::update_ci_node_settings(|ci| {
        if let Some(stale) = stale_panel_refusal(ci, expected) {
            return settings::SettingsWrite::Skip(Err(stale));
        }
        apply_local_edit(
            ci,
            enabled,
            max_concurrent_builds,
            repo_allowlist,
            min_free_disk_gb,
            edited_at,
        );
        settings::SettingsWrite::Persist(Ok(()))
    })
    .map_err(AppError::ConfigError)?
    .map_err(AppError::ConfigError)?;

    Ok(CommandResponse {
        success: true,
        message: Some("CI-node settings saved".to_string()),
        data: None,
    })
}

/// PURE: the refusal for a panel save made against a stale read, if it is one.
/// `expected` is the `last_directive_id` the panel loaded; a remote directive
/// applied since then moved the document's id, and resubmitting the panel's
/// older values would silently revert it.
pub(crate) fn stale_panel_refusal(
    current: &CiNodeSettings,
    expected: Option<uuid::Uuid>,
) -> Option<String> {
    (current.last_directive_id != expected).then(|| {
        format!(
            "a remote configuration directive changed the CI-node settings after this panel \
             loaded them (directive {}); reload the panel and save again so it is not \
             overwritten",
            current
                .last_directive_id
                .map_or_else(|| "none".to_string(), |u| u.to_string())
        )
    })
}

/// Write one local panel save into the persisted section.
///
/// Only the four fields this form has are written. Everything else is carried
/// through: `canonical_converge` (this form has no field for it, so it must not
/// DECIDE it — an unrelated save here cannot silently revoke a convergence
/// grant the owner made through the audited web/coord directive, nor invent
/// one; the same rule protects any field added later) and the coord
/// directive's bookkeeping (`last_directive_id` / `last_directive_requested_at`,
/// which only `ci_node::settings_directive` writes).
///
/// `local_edited_at` is stamped with the box's clock: a coord directive FETCHED
/// on a later connect that was sent before this edit is then not applied over
/// it (`settings_directive`, D2's local-edit branch).
pub(crate) fn apply_local_edit(
    ci: &mut CiNodeSettings,
    enabled: bool,
    max_concurrent_builds: Option<u32>,
    repo_allowlist: Vec<String>,
    min_free_disk_gb: u64,
    edited_at: chrono::DateTime<chrono::Utc>,
) {
    ci.enabled = enabled;
    ci.max_concurrent_builds = max_concurrent_builds;
    ci.repo_allowlist = repo_allowlist;
    ci.min_free_disk_gb = min_free_disk_gb;
    ci.local_edited_at = Some(edited_at);
}

/// Save the CI-node admission floors.
#[tauri::command]
pub fn save_ci_node_settings(
    enabled: bool,
    max_concurrent_builds: Option<u32>,
    repo_allowlist: Vec<String>,
    min_free_disk_gb: u64,
    expected_last_directive_id: Option<String>,
) -> Result<CommandResponse, String> {
    save_ci_node_settings_impl(
        enabled,
        max_concurrent_builds,
        repo_allowlist,
        min_free_disk_gb,
        expected_last_directive_id,
    )
    .map_err(String::from)
}

/// Tauri plugin exposing the resource-guard settings commands.
///
/// Left in place for parity with the rest of `commands/*_settings.rs`;
/// the runtime registration goes through main.rs's central
/// `generate_handler!`.
pub fn plugin<R: Runtime>() -> TauriPlugin<R> {
    PluginBuilder::new("qontinui_resource_guard_settings")
        .invoke_handler(tauri::generate_handler![
            get_session_guard_settings,
            save_session_guard_settings,
            get_ci_node_settings,
            save_ci_node_settings,
        ])
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    /// The ordering rule, on the pure predicate: only a strictly higher
    /// critical floor is a transposition. Equal floors ("warn and block at the
    /// same point") are a blunt but coherent choice, and the shipped defaults
    /// must of course be legal.
    #[test]
    fn only_a_strictly_higher_critical_floor_is_inverted() {
        assert!(session_floors_are_inverted(GIB, 3 * GIB));
        assert!(!session_floors_are_inverted(2 * GIB, 2 * GIB));
        assert!(!session_floors_are_inverted(3 * GIB, 3 * GIB / 2));
        let d = SessionGuardSettings::default();
        assert!(!session_floors_are_inverted(
            d.warn_free_commit_bytes,
            d.critical_free_commit_bytes
        ));
    }

    /// An inverted ladder is refused rather than persisted: with
    /// `critical > warn` a machine would block a spawn it had never warned
    /// about. The refusal must name both numbers, or the operator cannot see
    /// which of the two fields they transposed.
    #[test]
    fn inverted_floors_are_refused_before_any_write() {
        let err = save_session_guard_settings_impl(true, GIB, 3 * GIB, None, None, None)
            .expect_err("critical above warn must not persist");
        let msg = String::from(err);
        assert!(msg.contains(&GIB.to_string()), "{msg}");
        assert!(msg.contains(&(3 * GIB).to_string()), "{msg}");
    }

    /// The ordering rule on the CEILING lane, on its pure predicate — and it is
    /// the INVERSE comparison, which is the whole reason it is a separate
    /// function rather than a second call to the floor predicate.
    ///
    /// A ceiling's lighter verdict is the LOWER number, so `critical < warn` is
    /// the transposition. `session_floors_are_inverted` applied to the same pair
    /// would answer the opposite for every non-equal input; the assertions below
    /// pin exactly that, so a future edit that "deduplicates" the two predicates
    /// fails here instead of shipping a lane whose validation is upside down.
    #[test]
    fn only_a_strictly_lower_critical_ceiling_is_inverted() {
        assert!(thread_ceilings_are_inverted(Some(256), Some(200)));
        assert!(!thread_ceilings_are_inverted(Some(256), Some(256)));
        assert!(!thread_ceilings_are_inverted(Some(256), Some(400)));
        let d = SessionGuardSettings::default();
        assert!(!thread_ceilings_are_inverted(
            d.warn_thread_count,
            d.critical_thread_count
        ));
        // Half a pair is never a transposition: the unset half is the machine
        // default, which the fold coerces against on its own.
        assert!(!thread_ceilings_are_inverted(Some(1000), None));
        assert!(!thread_ceilings_are_inverted(None, Some(210)));

        // The two lanes disagree by construction on every non-equal pair.
        assert_ne!(
            thread_ceilings_are_inverted(Some(256), Some(400)),
            session_floors_are_inverted(256, 400),
            "a floor and a ceiling cannot share an ordering predicate"
        );
    }

    /// A stated ceiling above `THREAD_CEILING_ABS_MAX` is refused before any
    /// write — the fold would cut it, and a saved number the guard does not
    /// enforce is the defect this bound closes. Exactly AT the bound is legal,
    /// and an unset field is never checked.
    #[test]
    fn a_thread_ceiling_above_the_absolute_bound_is_refused() {
        let max = crate::resource_guard::THREAD_CEILING_ABS_MAX;
        assert_eq!(thread_ceiling_above_bound(Some(max), Some(max)), None);
        assert_eq!(thread_ceiling_above_bound(None, None), None);
        assert_eq!(
            thread_ceiling_above_bound(Some(256), Some(max + 1)),
            Some(max + 1)
        );
        let err =
            save_session_guard_settings_impl(true, 3 * GIB, GIB, Some(300), Some(max + 1), None)
                .expect_err("a ceiling past the bound must not persist");
        let msg = String::from(err);
        assert!(msg.contains(&(max + 1).to_string()), "{msg}");
        assert!(msg.contains(&max.to_string()), "{msg}");
    }

    /// An inverted CEILING ladder is refused rather than persisted, for the
    /// mirror of the floors' reason: with `critical < warn`, `evaluate_threads`
    /// (which tests critical first) makes every reading above the critical
    /// ceiling a refusal and the warn band between the two vanishes. The refusal
    /// names both numbers so the operator can see which field they transposed.
    #[test]
    fn inverted_thread_ceilings_are_refused_before_any_write() {
        let err = save_session_guard_settings_impl(true, 3 * GIB, GIB, Some(256), Some(200), None)
            .expect_err("a critical ceiling below the warn ceiling must not persist");
        let msg = String::from(err);
        assert!(msg.contains("256"), "{msg}");
        assert!(msg.contains("200"), "{msg}");
        assert!(
            msg.contains("thread"),
            "the refusal must say WHICH lane it is about: {msg}"
        );
    }

    /// A wildcard allowlist is refused locally exactly as
    /// `ci_node::settings_directive` refuses it remotely — including when it is
    /// hidden among real entries or padded with whitespace.
    #[test]
    fn wildcard_allowlist_is_refused() {
        assert!(allowlist_has_wildcard(&["*".to_string()]));
        assert!(allowlist_has_wildcard(&[
            "qontinui/qontinui-runner".to_string(),
            " * ".to_string(),
        ]));
        assert!(!allowlist_has_wildcard(&[
            "qontinui/qontinui-runner".to_string()
        ]));

        let err = save_ci_node_settings_impl(true, Some(1), vec!["*".to_string()], 20, None)
            .expect_err("a wildcard allowlist must not persist");
        assert!(String::from(err).contains("allowlist"));
    }

    /// A panel save made against a stale read (a remote directive applied
    /// after the panel loaded) is refused unwritten; a save whose loaded id
    /// still matches goes through.
    #[test]
    fn a_save_from_a_stale_panel_is_refused_unwritten() {
        let amb = crate::test_env::isolated_ambient();
        let id = uuid::Uuid::now_v7();
        let path = amb.write_settings_json(&format!(
            r#"{{"ci_node":{{"enabled":true,"repo_allowlist":["remote/repo"],"min_free_disk_gb":20,"last_directive_id":"{id}"}}}}"#
        ));
        let before = std::fs::read(&path).unwrap();

        // The panel loaded before the directive: it saw no id.
        let err = save_ci_node_settings_impl(false, None, vec!["old/repo".to_string()], 20, None)
            .expect_err("a stale panel must not revert the directive");
        let msg = String::from(err);
        assert!(msg.contains("reload"), "{msg}");
        // ResourceGuardSettings.tsx keys its automatic re-read on this exact
        // phrase; rewording it silently disables that reload.
        assert!(msg.contains("remote configuration directive"), "{msg}");
        assert_eq!(std::fs::read(&path).unwrap(), before);

        // A panel that loaded after it saves normally.
        save_ci_node_settings_impl(
            false,
            None,
            vec!["new/repo".to_string()],
            20,
            Some(id.to_string()),
        )
        .expect("a current panel saves");
        let ci = crate::settings::get_ci_node_settings();
        assert_eq!(ci.repo_allowlist, vec!["new/repo"]);
        assert!(ci.local_edited_at.is_some());
    }

    /// A zero disk floor disables the guard it names, so it is refused.
    #[test]
    fn zero_disk_floor_is_refused() {
        let err = save_ci_node_settings_impl(true, Some(1), Vec::new(), 0, None)
            .expect_err("a 0 GiB disk floor must not persist");
        assert!(String::from(err).contains("disk"));
    }

    /// An explicit concurrency outside the remote door's 1..=64 is refused;
    /// the local door must not be the looser of the two.
    #[test]
    fn out_of_range_concurrency_is_refused() {
        for n in [0, 65] {
            let err = save_ci_node_settings_impl(true, Some(n), Vec::new(), 20, None)
                .expect_err("out-of-range concurrency must not persist");
            assert!(String::from(err).contains("concurrent"), "n={n}");
        }
    }

    /// The local form owns four fields and nothing else: a save writes them
    /// and leaves the persisted convergence grant exactly as it found it on
    /// disk, whichever way it was set — so an unrelated local save can neither
    /// revoke a grant nor write back one a directive just revoked.
    #[test]
    fn a_local_save_leaves_the_persisted_convergence_grant_alone() {
        let _amb = crate::test_env::isolated_ambient();
        for granted in [true, false] {
            // Seeded through the whole-document writer, NOT the `ci_node`
            // writer under test.
            let mut doc = settings::Settings::default();
            doc.ci_node.canonical_converge = granted;
            settings::save_settings(&doc).expect("seed the device's grant");
            assert_eq!(settings::get_ci_node_settings().canonical_converge, granted);

            save_ci_node_settings_impl(
                true,
                Some(3),
                vec![" qontinui/qontinui-runner ".to_string(), "".to_string()],
                25,
                None,
            )
            .expect("a valid local save persists");

            let after = settings::get_ci_node_settings();
            assert!(after.enabled, "granted={granted}");
            assert_eq!(after.max_concurrent_builds, Some(3), "granted={granted}");
            assert_eq!(
                after.repo_allowlist,
                vec!["qontinui/qontinui-runner"],
                "granted={granted}"
            );
            assert_eq!(after.min_free_disk_gb, 25, "granted={granted}");
            assert_eq!(
                after.canonical_converge, granted,
                "a local save must not change the convergence grant"
            );
        }
    }

    /// The panel's suggestion payload names the suggestion, both host terms and
    /// the binding one.
    #[test]
    fn host_suggestion_payload_shape() {
        let v = host_suggestion_json(crate::ci_node::host_sizing::HostCapacity {
            mem_bytes: Some(368 * GIB),
            cpus: 48,
        });
        assert_eq!(v["suggested"], 12);
        assert_eq!(v["cpus"], 48);
        assert_eq!(v["mem_gib"], 368);
        assert_eq!(v["limiting_term"], "cores");
        // The unset resolution is labelled with its source and a count.
        let unset = &v["unset_resolves_to"];
        assert!(unset["count"].is_u64(), "{unset}");
        assert!(unset["source"].is_string(), "{unset}");
        assert!(
            v.get("effective").is_none(),
            "the old, misleading key is gone"
        );
        let unknown = host_suggestion_json(crate::ci_node::host_sizing::HostCapacity {
            mem_bytes: None,
            cpus: 8,
        });
        assert_eq!(unknown["suggested"], 1);
        assert!(unknown["mem_gib"].is_null());
        assert!(unknown["limiting_term"].is_null());
    }
}
