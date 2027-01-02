//! On-disk enrollment state for the machine-side capture agent.
//!
//! The capture agent runs on a developer's machine, captures that machine's
//! real dev-environment configuration (secret-free), and POSTs it to the
//! qontinui-web backend so the server can compute drift vs a canonical machine.
//!
//! Authentication is a per-machine API key (`mk_<token>`) — NOT a user JWT.
//! The key is minted ONCE by the enroll endpoint and stored in the encrypted
//! `SecureStorage` (see `secure_storage::store_agent_machine_key`). This file
//! holds only the NON-secret enrollment state: the backend URL, the
//! machine_id, the environment_id (returned by enroll), and when we enrolled.
//!
//! `~/.qontinui/env-agent.json` is written atomically (tmp + rename), mirroring
//! `fleet::write_last_budget_cache` / `pair::backfill_paired_tenant_id`.
//!
//! **`environment_id` is ALWAYS sourced from the enroll response — never
//! hardcoded.** Until the agent is enrolled (`is_enrolled()` false) the periodic
//! capture loop no-ops.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Persisted enrollment state for the env-capture agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvAgentConfig {
    /// qontinui-web backend base URL (e.g. `http://localhost:8000` or
    /// `https://qontinui.io`). The capture PUT targets
    /// `{backend_url}/api/v1/devenv/agent/environments/{environment_id}/config`.
    pub backend_url: String,
    /// Stable per-machine identity returned by the enroll endpoint. Matches the
    /// `machine_id` carried in the enroll request (or the server-assigned one
    /// when the request sent `null`).
    pub machine_id: String,
    /// Environment this machine is enrolled into. Returned by the enroll
    /// response — NEVER hardcoded. Capture pushes target this id.
    pub environment_id: String,
    /// RFC3339 timestamp of when enrollment succeeded. Informational; `None`
    /// for a hand-written config that omitted it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrolled_at: Option<String>,
    /// Directory the toolchain `--version` probes run in — the **declared
    /// capture scope**.
    ///
    /// The `versions` section's `node`/`python`/`rustc` keys are OBSERVED values
    /// from bounded `<cmd> --version` shells, so their answer depends on the cwd
    /// and PATH the probe runs under. Before this field existed the probe simply
    /// inherited the runner process's cwd, which made the captured value a
    /// function of how the runner happened to be launched — two processes on one
    /// box could legitimately report different versions, and the drift oracle
    /// they feed was correspondingly non-deterministic.
    ///
    /// `None` (the common case) resolves to the user's home directory, which
    /// measures the box's DEFAULT toolchain — what shim-based managers (rustup's
    /// default toolchain, `nvm alias default`, `pyenv global`) answer outside any
    /// project tree. Set this to a project root to measure that tree instead;
    /// that is also the root a P2b apply anchors a pinfile to.
    ///
    /// Set it with `qontinui-runner env scope-root --path <dir>` (which validates
    /// the directory and stores it absolute) rather than by hand — the value
    /// **must be an absolute path**. A relative one is rejected at probe time,
    /// because it would resolve against the runner's launch directory and so
    /// reintroduce exactly the launch-dependence this field exists to remove.
    ///
    /// See [`super::collectors::resolve_probe_scope`] for the full resolution
    /// order and the rejection reasons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_root: Option<String>,
    /// Which remote OWNERS the `repos` section may report — e.g.
    /// `["qontinui"]`.
    ///
    /// The `repos` collector auto-discovers checkouts under the workspace root,
    /// which is zero-configuration but would otherwise sweep a developer's
    /// unrelated personal repositories into the environment's canonical config.
    /// That is not merely untidy: the server's drift oracle reports a key
    /// present on the target but absent from canonical as an `added` delta that
    /// **breaks `in_sync`**, so an unfiltered box would show permanent,
    /// unclearable drift while being genuinely in sync.
    ///
    /// **Empty (the default) means NO FILTER, not "report nothing".** An empty
    /// allowlist that suppressed everything would make an unconfigured box
    /// publish silence — and an absent fact being indistinguishable from "in
    /// sync" is the exact failure the `repos` section exists to end.
    ///
    /// Matching is on the canonical URL's owner segment, case-insensitively:
    /// forges treat owner names case-insensitively, and two boxes spelling one
    /// owner differently must not read as different repositories.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repo_owner_allowlist: Vec<String>,
}

impl EnvAgentConfig {
    /// Path of `~/.qontinui/env-agent.json` for the current user.
    pub fn path() -> Option<PathBuf> {
        crate::ambient::qontinui_dir().map(|d| d.join("env-agent.json"))
    }

    /// Load the persisted config, or `None` when the file is absent /
    /// unreadable / unparseable. A missing file is the common "never enrolled"
    /// case, so a `None` return is not an error.
    pub fn load() -> Option<Self> {
        let path = Self::path()?;
        let bytes = std::fs::read(&path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Persist this config in one step, creating `~/.qontinui/` if needed.
    /// Every runner of this machine writes the same file.
    pub fn save(&self) -> Result<(), String> {
        let path = Self::path().ok_or_else(|| "could not resolve home directory".to_string())?;
        self.save_to(&path)
    }

    /// [`Self::save`] to an explicit path.
    fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        let pretty = serde_json::to_vec_pretty(self)
            .map_err(|e| format!("serialize env-agent.json: {e}"))?;
        crate::fs_atomic::atomic_write(path, &pretty)
            .map_err(|e| format!("write {}: {e}", path.display()))
    }

    /// True when a machine_id + environment_id are both present and non-empty.
    /// The presence of an actual `mk_` key is a separate concern owned by
    /// `secure_storage::get_agent_machine_key`; callers that POST also check
    /// that.
    pub fn is_enrolled(&self) -> bool {
        !self.machine_id.trim().is_empty() && !self.environment_id.trim().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_round_trips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("env-agent.json");
        let cfg = EnvAgentConfig {
            backend_url: "http://localhost:8000".to_string(),
            machine_id: "machine-abc".to_string(),
            environment_id: "env-123".to_string(),
            enrolled_at: Some("2026-06-22T00:00:00Z".to_string()),
            scope_root: Some("D:/qontinui-root".to_string()),
            repo_owner_allowlist: Vec::new(),
        };
        let pretty = serde_json::to_vec_pretty(&cfg).unwrap();
        std::fs::write(&path, pretty).unwrap();
        let loaded: EnvAgentConfig =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(loaded.machine_id, "machine-abc");
        assert_eq!(loaded.environment_id, "env-123");
        assert_eq!(loaded.scope_root.as_deref(), Some("D:/qontinui-root"));
        assert!(loaded.is_enrolled());
    }

    #[test]
    fn is_enrolled_false_when_ids_blank() {
        let cfg = EnvAgentConfig {
            backend_url: "http://localhost:8000".to_string(),
            machine_id: "".to_string(),
            environment_id: "".to_string(),
            enrolled_at: None,
            scope_root: None,
            repo_owner_allowlist: Vec::new(),
        };
        assert!(!cfg.is_enrolled());
    }

    /// A config written before `scope_root` existed must still load, with the
    /// field absent rather than erroring — the field is `#[serde(default)]` and
    /// every enrolled box on the fleet has such a file on disk today.
    #[test]
    fn legacy_config_without_scope_root_deserializes() {
        let raw = r#"{"backend_url":"http://h:8000","machine_id":"m","environment_id":"e"}"#;
        let parsed: EnvAgentConfig = serde_json::from_str(raw).expect("must decode");
        assert!(parsed.scope_root.is_none());
        assert!(parsed.is_enrolled());
    }

    /// `scope_root` is skipped when None, so an unconfigured box's file keeps its
    /// existing shape — no spurious `"scope_root": null` churn on every save.
    #[test]
    fn scope_root_omitted_from_json_when_unset() {
        let cfg = EnvAgentConfig {
            backend_url: "http://h:8000".to_string(),
            machine_id: "m".to_string(),
            environment_id: "e".to_string(),
            enrolled_at: None,
            scope_root: None,
            repo_owner_allowlist: Vec::new(),
        };
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(!json.contains("scope_root"), "got {json}");
    }

    #[test]
    fn legacy_config_without_enrolled_at_deserializes() {
        let raw = r#"{"backend_url":"http://h:8000","machine_id":"m","environment_id":"e"}"#;
        let parsed: EnvAgentConfig = serde_json::from_str(raw).expect("must decode");
        assert!(parsed.enrolled_at.is_none());
        assert!(parsed.is_enrolled());
    }

    /// Every runner of this machine writes this file, so none may use a temp
    /// name that another could be using.
    #[test]
    fn a_squatted_temp_name_does_not_stop_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("env-agent.json");
        std::fs::create_dir(path.with_extension("json.tmp")).unwrap();
        let cfg = EnvAgentConfig {
            backend_url: String::new(),
            machine_id: "machine-abc".to_string(),
            environment_id: String::new(),
            enrolled_at: None,
            scope_root: None,
            repo_owner_allowlist: Vec::new(),
        };
        cfg.save_to(&path).unwrap();
        let saved: EnvAgentConfig = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.machine_id, "machine-abc");
    }
}
