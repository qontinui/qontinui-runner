//! Durable runner-local registry of looping agents.
//!
//! ## Design choice: JSON store, not a DB table
//!
//! Matches the house pattern for runner-local durable session/lifecycle
//! registries: `session_lifecycle_store.rs` (`~/.qontinui/runner/
//! terminal-sessions.json`) and `pane_store.rs` both use a single JSON file
//! rewritten atomically via temp-file + rename, with a tolerant per-record
//! load so one malformed row never wipes the store. The runner's embedded DB
//! is used for high-volume operational data, not for small operator-facing
//! config registries — and Phase 2 moves authoring to qontinui-web anyway, at
//! which point this file becomes the offline-fallback projection, which a
//! JSON file models better than a schema-migrated table.
//!
//! ## Record shape
//!
//! `id -> { def, runtime }` where [`LoopingAgentDef`] is the (Phase-2
//! web-authored) definition and [`LoopingAgentRuntime`] is the runner's own
//! durable spawn bookkeeping (current terminal / claude-session ids, cycle
//! counters) that lets a runner restart re-attach to a still-live tab instead
//! of spawning a duplicate.
//!
//! ## Default posture
//!
//! The built-in Merge Shepherd is seeded `enabled=true` /
//! `desired_state=running` (operator decision 2026-10-30). The seed only
//! inserts a row that is ABSENT, so a runner whose registry already holds a
//! Merge Shepherd row keeps the operator's choice; an operator turns it off
//! with the `looping_agent_set_enabled` command.
//!
//! The built-in Overlord is seeded the other way round: `enabled=false` /
//! `desired_state=stopped` (plan
//! `2026-10-01-overlord-session-supervisor-classifies-stops-and-absorbs-avoidable-escalations`
//! Phase 3). It acts on other sessions, so it starts only when it is ARMED:
//! by coord's armed `overlord` rule, or by an operator's explicit local enable
//! (`looping_agent_set_enabled`), and either way only on the instance that
//! wins the `overlord` role slot: the primary, or a secondary started with
//! `QONTINUI_LOOPING_AGENT_ALLOW_SECONDARY=1`. Arming waits on the plan's attribution
//! exit bar (§ Gates, the 2026-12-13 amendment). The same absent-only seed
//! applies.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tracing::warn;

/// Registry id of the built-in Merge Shepherd (Phase 1's single agent).
pub const MERGE_SHEPHERD_ID: &str = "merge-shepherd";

/// Registry id of the built-in Overlord, the looping session supervisor (plan
/// `2026-10-01-overlord-session-supervisor-classifies-stops-and-absorbs-avoidable-escalations`
/// Phase 3). Also its `playbook_ref`, so it names its coord
/// `agent_playbook/overlord` document.
pub const OVERLORD_ID: &str = "overlord";

/// Whether the supervisor should be keeping this agent's tab alive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesiredState {
    /// Keep a live tab running the playbook loop (spawn / nudge / relaunch /
    /// respawn as needed).
    Running,
    /// Do not supervise: no nudges, no relaunches, no respawns. An existing
    /// tab is left alone for the operator to inspect/close.
    Stopped,
}

/// Relaunch/self-heal knobs for one looping agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LifecyclePolicy {
    /// Proactively relaunch a FRESH claude (new `--session-id`, re-read
    /// journal) after this many cycles even if no context-low marker was
    /// seen — the backstop that keeps a long-lived loop from ever nearing
    /// the context limit. Minimum 1 (a 0 is treated as 1 by the policy core).
    pub relaunch_every_cycles: u32,
    /// After a (re)spawn, leave the fresh session alone for this long before
    /// evaluating idle/nudge/relaunch against it (lets the CLI boot and start
    /// its first cycle without a premature nudge racing the startup paint).
    pub spawn_grace_secs: u64,
    /// Context-low relaunch threshold: when the on-screen
    /// "Context left until auto-compact: N%" marker parses to a percentage at
    /// or below this, the supervisor relaunches fresh at the next idle tick.
    pub context_low_threshold_pct: u32,
}

impl Default for LifecyclePolicy {
    fn default() -> Self {
        Self {
            relaunch_every_cycles: 8,
            spawn_grace_secs: 90,
            context_low_threshold_pct: 15,
        }
    }
}

/// One looping-agent definition — the (future) web-authored record. The
/// built-in instances are hard-coded and seeded from [`builtin_merge_shepherd`]
/// and [`builtin_overlord`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopingAgentDef {
    /// Stable registry id (the map key).
    pub id: String,
    /// Human-readable name — used as the visible tab title.
    pub name: String,
    /// Which bundled playbook drives this agent (resolved via
    /// [`crate::looping_agent::playbook::playbook_for`]). Phase 2 lets a
    /// web-served record override the bundled content.
    pub playbook_ref: String,
    /// Minimum spacing between cycle STARTS. The nudge fires only when the
    /// tab is idle AND this much time has passed since the last cycle began,
    /// so an over-long cycle naturally stretches the interval.
    pub cadence_secs: u64,
    /// Repos this agent shepherds. Empty = "all repos this tenant owns"
    /// (the playbook's own default scope).
    #[serde(default)]
    pub repos: Vec<String>,
    /// Absolute path of the agent's durable journal — its real memory.
    pub journal_path: String,
    /// Relaunch/self-heal knobs.
    #[serde(default)]
    pub lifecycle_policy: LifecyclePolicy,
    /// Master switch. `false` ⇒ the supervisor ignores this agent entirely.
    pub enabled: bool,
    /// Operational target state (see [`DesiredState`]).
    pub desired_state: DesiredState,
}

/// The runner's durable spawn bookkeeping for one agent. Persisted so a
/// runner restart can RE-ATTACH to a still-live (boot-restored) tab instead
/// of spawning a duplicate shepherd, and so cycle counters survive restarts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LoopingAgentRuntime {
    /// Terminal id of the tab currently (or last) hosting this agent.
    pub terminal_id: Option<String>,
    /// The pinned `--session-id` of the current (or last) spawn — the key
    /// into the session lifecycle store for restart re-attach.
    pub claude_session_id: Option<String>,
    /// Cycles run since the last FRESH spawn: the spawn's own cycle counts once
    /// its first transcript turn is observed (`first_turn_seen_at_ms`), and
    /// each nudge increments. Compared against
    /// [`LifecyclePolicy::relaunch_every_cycles`].
    pub cycles_since_relaunch: u32,
    /// Unix millis of the last fresh spawn/relaunch.
    pub last_spawn_at_ms: Option<i64>,
    /// Unix millis when the most recent cycle was started (spawn or nudge).
    pub last_cycle_started_at_ms: Option<i64>,
    /// Total fresh relaunches over this agent's lifetime (observability).
    pub relaunch_count: u32,
    /// Unix millis when the CURRENT spawn's transcript was first observed —
    /// the first turn Claude Code actually ran. `None` until then, and cleared
    /// on every spawn/relaunch. No cycle is counted before it, so a launch that
    /// hangs (on the trust prompt, say) never reads as progress (plan
    /// `2026-10-28-merge-shepherd-slot-is-won-by-any-runner-regardless-of-role-or-load`
    /// D6).
    pub first_turn_seen_at_ms: Option<i64>,
}

/// One persisted registry row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopingAgentRecord {
    pub def: LoopingAgentDef,
    #[serde(default)]
    pub runtime: LoopingAgentRuntime,
}

/// The built-in Merge Shepherd definition (Tier-1 playbook bundled in the
/// runner — see `playbook.rs`). `journal_path` is caller-supplied because the
/// pure lib can't resolve the home dir consistently with the bin's
/// port-namespacing rules. Seeded ENABLED (see module doc).
pub fn builtin_merge_shepherd(journal_path: String) -> LoopingAgentDef {
    LoopingAgentDef {
        id: MERGE_SHEPHERD_ID.to_string(),
        name: "Merge Shepherd".to_string(),
        playbook_ref: MERGE_SHEPHERD_ID.to_string(),
        // Playbook default cycle interval: 5 minutes.
        cadence_secs: 300,
        // Empty = all repos this tenant owns (the playbook's default scope).
        repos: Vec::new(),
        journal_path,
        lifecycle_policy: LifecyclePolicy::default(),
        enabled: true,
        desired_state: DesiredState::Running,
    }
}

/// The built-in Overlord definition (bundled fallback playbook in
/// `overlord-playbook.md`, see `playbook.rs`). Seeded DISABLED and STOPPED:
/// it acts on other sessions, so only an arming may start it: coord's armed
/// `overlord` rule, or an operator's explicit local enable (see module doc).
/// `journal_path` is caller-supplied for the same reason as
/// [`builtin_merge_shepherd`]'s.
pub fn builtin_overlord(journal_path: String) -> LoopingAgentDef {
    LoopingAgentDef {
        id: OVERLORD_ID.to_string(),
        name: "Overlord".to_string(),
        playbook_ref: OVERLORD_ID.to_string(),
        // Minimum spacing of cycle starts; a cycle that runs long starts the
        // next one later. A stop becomes visible 30 minutes after the session's
        // last turn ended (the plan's grace period), and the next overlord cycle
        // reaches it when fewer than six stops are queued ahead of it (it is
        // among the cycle's first six, the playbook's per-cycle cap). That is
        // the "within one tick of the stop" Phase 3's recall clause measures,
        // where a tick is one overlord cycle, not the supervisor's 5 s tick;
        // the six-per-cycle cap is the clause's recall risk.
        cadence_secs: 600,
        // Not repo-scoped: its scope is this device's sessions.
        repos: Vec::new(),
        journal_path,
        lifecycle_policy: LifecyclePolicy::default(),
        enabled: false,
        desired_state: DesiredState::Stopped,
    }
}

/// Durable map of `agent_id -> LoopingAgentRecord`. Every mutation takes the
/// lock and rewrites the backing file atomically (temp + rename). Mirrors
/// `SessionLifecycleStore`'s posture: a write failure is logged, never
/// propagated (the in-memory map still reflects the mutation).
#[derive(Debug)]
pub struct LoopingAgentRegistry {
    path: PathBuf,
    map: Mutex<HashMap<String, LoopingAgentRecord>>,
}

impl LoopingAgentRegistry {
    /// Open (or initialize) the registry at `path`, loading any existing map
    /// with per-record tolerance (one malformed row is warn-dropped, the rest
    /// are kept).
    pub fn open(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let map = load_map(&path);
        Ok(Self {
            path,
            map: Mutex::new(map),
        })
    }

    /// Seed the built-in Merge Shepherd iff absent. Returns `true` when the
    /// row was inserted. NEVER overwrites an existing row (operator edits —
    /// enabled state, cadence — survive upgrades).
    pub fn seed_merge_shepherd(&self, journal_path: String) -> bool {
        self.seed_builtin(builtin_merge_shepherd(journal_path))
    }

    /// Seed the built-in Overlord iff absent, DISABLED and STOPPED. Returns
    /// `true` when the row was inserted. Same never-overwrite rule as
    /// [`Self::seed_merge_shepherd`].
    pub fn seed_overlord(&self, journal_path: String) -> bool {
        self.seed_builtin(builtin_overlord(journal_path))
    }

    /// Insert `def` under its id iff no row holds that id.
    fn seed_builtin(&self, def: LoopingAgentDef) -> bool {
        let mut m = self.lock();
        if m.contains_key(&def.id) {
            return false;
        }
        m.insert(
            def.id.clone(),
            LoopingAgentRecord {
                def,
                runtime: LoopingAgentRuntime::default(),
            },
        );
        self.persist(&m);
        true
    }

    /// Clone of every record, ordered by id for stable presentation.
    pub fn list(&self) -> Vec<LoopingAgentRecord> {
        let m = self.lock();
        let mut v: Vec<LoopingAgentRecord> = m.values().cloned().collect();
        v.sort_by(|a, b| a.def.id.cmp(&b.def.id));
        v
    }

    /// Clone of one record by id.
    pub fn get(&self, id: &str) -> Option<LoopingAgentRecord> {
        self.lock().get(id).cloned()
    }

    /// Flip an agent's master switch. `enabled=true` also sets
    /// `desired_state=Running`; `enabled=false` sets `Stopped` (the two are
    /// deliberately coupled in Phase 1 — one operator-facing switch).
    /// Returns the updated record, or `None` for an unknown id.
    pub fn set_enabled(&self, id: &str, enabled: bool) -> Option<LoopingAgentRecord> {
        let mut m = self.lock();
        let rec = m.get_mut(id)?;
        rec.def.enabled = enabled;
        rec.def.desired_state = if enabled {
            DesiredState::Running
        } else {
            DesiredState::Stopped
        };
        let updated = rec.clone();
        self.persist(&m);
        Some(updated)
    }

    /// Mutate an agent's runtime bookkeeping in place (spawn/nudge/relaunch
    /// bookkeeping). No-op for an unknown id.
    pub fn update_runtime(&self, id: &str, f: impl FnOnce(&mut LoopingAgentRuntime)) {
        let mut m = self.lock();
        let Some(rec) = m.get_mut(id) else {
            return;
        };
        f(&mut rec.runtime);
        self.persist(&m);
    }

    /// Poison-tolerant lock (house style — a panicked writer must not wedge
    /// every later reader; the map is always internally consistent because
    /// mutations are single-call).
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, LoopingAgentRecord>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Best-effort atomic flush. Called with the lock held, so an older map
    /// never replaces a newer one. A write failure is logged, not propagated.
    fn persist(&self, map: &HashMap<String, LoopingAgentRecord>) {
        if let Err(e) = crate::fs_atomic::replace_json(&self.path, map) {
            warn!(
                error = %e,
                path = %self.path.display(),
                "looping_agent registry: persist failed — kept in memory only"
            );
        }
    }
}

/// Tolerant two-stage load: parse the top-level object, then each record
/// individually — one malformed row is warn-dropped, the rest kept (the
/// `session_lifecycle_store::load_map` posture, minus the `.corrupt` sidecar:
/// this registry is tiny and seedable, so a dropped row is re-seedable).
fn load_map(path: &Path) -> HashMap<String, LoopingAgentRecord> {
    if !path.exists() {
        return HashMap::new();
    }
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            warn!(error = %e, "looping_agent registry: read failed — starting empty");
            return HashMap::new();
        }
    };
    let raw: HashMap<String, serde_json::Value> = match serde_json::from_slice(&bytes) {
        Ok(raw) => raw,
        Err(e) => {
            warn!(
                error = %e,
                path = %path.display(),
                "looping_agent registry: corrupt file (not a JSON object) — starting empty"
            );
            return HashMap::new();
        }
    };
    let mut map = HashMap::with_capacity(raw.len());
    for (key, value) in raw {
        match serde_json::from_value::<LoopingAgentRecord>(value) {
            Ok(rec) => {
                map.insert(key, rec);
            }
            Err(e) => warn!(
                error = %e,
                key = %key,
                "looping_agent registry: malformed record — dropped, keeping the rest"
            ),
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn seed_is_enabled_and_running_by_default() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("looping-agents.json");
        let reg = LoopingAgentRegistry::open(&path).unwrap();

        assert!(reg.seed_merge_shepherd("C:/j/journal.jsonl".to_string()));
        let rec = reg.get(MERGE_SHEPHERD_ID).expect("seeded");
        // Operator decision 2026-10-30: the built-in ships on.
        assert!(rec.def.enabled, "built-in must seed enabled");
        assert_eq!(rec.def.desired_state, DesiredState::Running);
        assert_eq!(rec.def.cadence_secs, 300);
        assert_eq!(rec.def.lifecycle_policy.relaunch_every_cycles, 8);
        assert_eq!(rec.def.journal_path, "C:/j/journal.jsonl");
        assert!(rec.def.repos.is_empty(), "empty repos = all tenant repos");
        assert_eq!(rec.runtime, LoopingAgentRuntime::default());

        // Second seed is a no-op (idempotent across boots).
        assert!(!reg.seed_merge_shepherd("C:/other.jsonl".to_string()));
        assert_eq!(
            reg.get(MERGE_SHEPHERD_ID).unwrap().def.journal_path,
            "C:/j/journal.jsonl",
            "reseed must not clobber the existing row"
        );
    }

    #[test]
    fn the_overlord_seeds_disabled_and_stopped() {
        let dir = tempdir().unwrap();
        let reg = LoopingAgentRegistry::open(dir.path().join("r.json")).unwrap();

        assert!(reg.seed_overlord("C:/o/journal.jsonl".to_string()));
        let rec = reg.get(OVERLORD_ID).expect("seeded");
        // It acts on other sessions: it seeds stopped, and only an arming
        // (coord's rule or an operator's local enable) starts it.
        assert!(!rec.def.enabled, "the overlord must seed disabled");
        assert_eq!(rec.def.desired_state, DesiredState::Stopped);
        assert_eq!(rec.def.playbook_ref, OVERLORD_ID);
        assert_eq!(rec.def.journal_path, "C:/o/journal.jsonl");
        assert!(rec.def.repos.is_empty());
        assert_eq!(rec.runtime, LoopingAgentRuntime::default());

        // Idempotent, and independent of the shepherd's row.
        assert!(!reg.seed_overlord("C:/other.jsonl".to_string()));
        assert!(reg.seed_merge_shepherd("C:/j.jsonl".to_string()));
        let ids: Vec<String> = reg.list().into_iter().map(|r| r.def.id).collect();
        assert_eq!(
            ids,
            vec![MERGE_SHEPHERD_ID.to_string(), OVERLORD_ID.to_string()]
        );
        assert!(!reg.get(OVERLORD_ID).unwrap().def.enabled);
        assert!(reg.get(MERGE_SHEPHERD_ID).unwrap().def.enabled);
    }

    #[test]
    fn an_operator_enabled_overlord_survives_a_reseed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("r.json");
        {
            let reg = LoopingAgentRegistry::open(&path).unwrap();
            reg.seed_overlord("C:/o.jsonl".to_string());
            reg.set_enabled(OVERLORD_ID, true).unwrap();
        }
        // "Upgrade + reboot": the seed must not put the operator's switch back.
        let reg = LoopingAgentRegistry::open(&path).unwrap();
        assert!(!reg.seed_overlord("C:/o.jsonl".to_string()));
        let rec = reg.get(OVERLORD_ID).unwrap();
        assert!(rec.def.enabled);
        assert_eq!(rec.def.desired_state, DesiredState::Running);
    }

    #[test]
    fn seed_never_clobbers_operator_edits_across_boots() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("looping-agents.json");
        {
            let reg = LoopingAgentRegistry::open(&path).unwrap();
            reg.seed_merge_shepherd("C:/j.jsonl".to_string());
            reg.set_enabled(MERGE_SHEPHERD_ID, false).unwrap();
        }
        // "Upgrade + reboot": reopen and reseed.
        let reg = LoopingAgentRegistry::open(&path).unwrap();
        assert!(!reg.seed_merge_shepherd("C:/j.jsonl".to_string()));
        let rec = reg.get(MERGE_SHEPHERD_ID).unwrap();
        assert!(!rec.def.enabled, "operator disable survives reseed");
        assert_eq!(rec.def.desired_state, DesiredState::Stopped);
    }

    #[test]
    fn set_enabled_couples_desired_state() {
        let dir = tempdir().unwrap();
        let reg = LoopingAgentRegistry::open(dir.path().join("r.json")).unwrap();
        reg.seed_merge_shepherd("C:/j.jsonl".to_string());

        let on = reg.set_enabled(MERGE_SHEPHERD_ID, true).unwrap();
        assert!(on.def.enabled);
        assert_eq!(on.def.desired_state, DesiredState::Running);

        let off = reg.set_enabled(MERGE_SHEPHERD_ID, false).unwrap();
        assert!(!off.def.enabled);
        assert_eq!(off.def.desired_state, DesiredState::Stopped);

        assert!(reg.set_enabled("no-such-agent", true).is_none());
    }

    #[test]
    fn runtime_updates_persist_across_reload() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("r.json");
        {
            let reg = LoopingAgentRegistry::open(&path).unwrap();
            reg.seed_merge_shepherd("C:/j.jsonl".to_string());
            reg.update_runtime(MERGE_SHEPHERD_ID, |rt| {
                rt.terminal_id = Some("term-1".to_string());
                rt.claude_session_id = Some("sess-1".to_string());
                rt.cycles_since_relaunch = 3;
                rt.last_spawn_at_ms = Some(1000);
                rt.last_cycle_started_at_ms = Some(2000);
                rt.relaunch_count = 2;
            });
            // Unknown id: no-op, no panic.
            reg.update_runtime("ghost", |rt| rt.cycles_since_relaunch = 99);
        }
        let reg = LoopingAgentRegistry::open(&path).unwrap();
        let rt = reg.get(MERGE_SHEPHERD_ID).unwrap().runtime;
        assert_eq!(rt.terminal_id.as_deref(), Some("term-1"));
        assert_eq!(rt.claude_session_id.as_deref(), Some("sess-1"));
        assert_eq!(rt.cycles_since_relaunch, 3);
        assert_eq!(rt.last_spawn_at_ms, Some(1000));
        assert_eq!(rt.last_cycle_started_at_ms, Some(2000));
        assert_eq!(rt.relaunch_count, 2);
    }

    #[test]
    fn tolerant_load_drops_bad_record_keeps_good() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("r.json");
        let file = r#"{
            "good": {
                "def": {
                    "id":"good","name":"Good","playbookRef":"merge-shepherd",
                    "cadenceSecs":300,"journalPath":"C:/j.jsonl",
                    "enabled":false,"desiredState":"stopped"
                }
            },
            "bad": { "def": { "id": 42 } }
        }"#;
        std::fs::write(&path, file).unwrap();
        let reg = LoopingAgentRegistry::open(&path).unwrap();
        assert!(reg.get("good").is_some(), "valid row kept");
        assert!(reg.get("bad").is_none(), "malformed row dropped");
        // Defaults filled in for omitted optional fields.
        let good = reg.get("good").unwrap();
        assert_eq!(good.def.lifecycle_policy, LifecyclePolicy::default());
        assert!(good.def.repos.is_empty());
        assert_eq!(good.runtime, LoopingAgentRuntime::default());
    }

    #[test]
    fn corrupt_file_starts_empty_and_is_reseedable() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("r.json");
        std::fs::write(&path, b"not json at all").unwrap();
        let reg = LoopingAgentRegistry::open(&path).unwrap();
        assert!(reg.list().is_empty());
        assert!(reg.seed_merge_shepherd("C:/j.jsonl".to_string()));
        assert_eq!(reg.list().len(), 1);
    }

    #[test]
    fn record_round_trips_through_serde() {
        let mut def = builtin_merge_shepherd("C:/j.jsonl".to_string());
        def.repos = vec!["qontinui/qontinui-runner".to_string()];
        def.enabled = true;
        def.desired_state = DesiredState::Running;
        let rec = LoopingAgentRecord {
            def,
            runtime: LoopingAgentRuntime {
                terminal_id: Some("t".to_string()),
                claude_session_id: Some("s".to_string()),
                cycles_since_relaunch: 5,
                last_spawn_at_ms: Some(1),
                last_cycle_started_at_ms: Some(2),
                relaunch_count: 1,
                first_turn_seen_at_ms: Some(3),
            },
        };
        let json = serde_json::to_string(&rec).unwrap();
        // Wire shape is camelCase + snake_case desired_state values.
        assert!(json.contains("\"desiredState\":\"running\""), "{json}");
        assert!(json.contains("\"relaunchEveryCycles\":8"), "{json}");
        let back: LoopingAgentRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back, rec);
    }

    /// The supervisor loop and the operator's switch both write. The file ends
    /// up with the last map: no writer uses another's temp file, and no older
    /// map replaces a newer one.
    #[test]
    fn many_writers_at_once_leave_the_last_map_on_disk() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("r.json");
        let reg = LoopingAgentRegistry::open(&path).unwrap();
        reg.seed_merge_shepherd("C:/j.jsonl".to_string());
        std::thread::scope(|s| {
            for _ in 0..8 {
                let reg = &reg;
                s.spawn(move || {
                    for _ in 0..25 {
                        reg.update_runtime(MERGE_SHEPHERD_ID, |rt| rt.cycles_since_relaunch += 1);
                    }
                });
            }
        });
        let on_disk = LoopingAgentRegistry::open(&path).unwrap();
        let record = on_disk.get(MERGE_SHEPHERD_ID).unwrap();
        assert_eq!(record.runtime.cycles_since_relaunch, 8 * 25);
    }

    /// What lies at the one temp name every write used to share is in nobody's
    /// way.
    #[test]
    fn a_squatted_temp_name_does_not_stop_a_write() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("r.json");
        std::fs::create_dir(path.with_extension("json.tmp")).unwrap();
        let reg = LoopingAgentRegistry::open(&path).unwrap();
        reg.seed_merge_shepherd("C:/j.jsonl".to_string());
        reg.set_enabled(MERGE_SHEPHERD_ID, false).unwrap();
        let on_disk = LoopingAgentRegistry::open(&path).unwrap();
        assert!(!on_disk.get(MERGE_SHEPHERD_ID).unwrap().def.enabled);
    }
}
