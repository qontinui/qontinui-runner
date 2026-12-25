//! Dev-mode service defaults.
//!
//! When the runner starts in development mode, this module provides default
//! ProcessConfig entries for the services the runner should manage (Docker,
//! Backend, Frontend, Embedding), given a workspace root its caller resolved.
//!
//! These defaults are only injected when:
//! - The runner is in dev-mode (debug build or QONTINUI_ENV=development)
//! - The user has not already configured managed processes for these ports
//! - The workspace root resolves
//!
//! ## This module no longer answers "where is the workspace root"
//!
//! It used to, with a private `find_workspace_root()` + `is_qontinui_workspace()`
//! pair — the EIGHTH answer to that one question in this crate. It carried no
//! `D:` literal, which is why it survived slice 1's sweep, but it broke the two
//! rules the plan exists to establish, both of which are stated authoritatively
//! by `env_agent::collectors::resolve_probe_scope` and by
//! `qontinui_types::paths`' own header:
//!
//! - its rung 2 was the **inherited cwd**, which makes resolution a function of
//!   how the runner happened to be launched;
//! - its predicate was `<dir>/qontinui-web/{backend,frontend}` existing, with no
//!   `.git` check — the loose-predicate class that produced eight false anchors
//!   on the author's machine when the shell `resolve_workspace_root` idiom first
//!   shipped, each anchoring one directory too low.
//!
//! Both functions are deleted, not wrapped; callers ask
//! [`crate::workspace_paths`] instead (plan
//! `2026-08-04-remove-hardcoded-machine-paths-from-product-code`, slice 5
//! Phase 8). `$QONTINUI_PARENT_DIR`, which the old resolver consumed as a final
//! candidate, is deliberately NOT folded into `workspace_paths`: it names the
//! dev-services parent, a different concept, and aliasing it would widen the one
//! door to admit a value that was never validated as a workspace root.

use std::collections::HashMap;
use std::path::Path;

use tracing::{info, warn};

use crate::error_monitor::types::ParserType;
use crate::process_capture::ProcessConfig;

/// Well-known service identifiers for dev services.
/// Using deterministic IDs so we can detect and update them across restarts.
const DOCKER_SERVICE_ID_SUFFIX: &str = "dev-docker";
const BACKEND_SERVICE_ID_SUFFIX: &str = "dev-backend";
const FRONTEND_SERVICE_ID_SUFFIX: &str = "dev-frontend";
const EMBEDDING_SERVICE_ID_SUFFIX: &str = "dev-embedding";

/// The port the embedding service listens on.
pub(crate) const EMBEDDING_PORT: u16 = 8001;

/// Names a dev-service default used to carry, each with the id suffix of the
/// default that carried it. A stored entry still wearing one was named by the
/// runner, not by the user, so `upgrade_and_dedupe_configs` matches it to that
/// default and gives it the default's current name; any other name is the
/// user's and is kept.
const RETIRED_DEFAULT_NAMES: &[(&str, &str)] = &[(
    DOCKER_SERVICE_ID_SUFFIX,
    "Docker Services (PostgreSQL, Redis, MinIO)",
)];

/// The default that carried `name`, when `name` is one of
/// `RETIRED_DEFAULT_NAMES` and that default is among `defaults`.
fn retired_name_owner<'a>(
    defaults: &'a [ProcessConfig],
    workspace: &Path,
    name: &str,
) -> Option<&'a ProcessConfig> {
    let (suffix, _) = RETIRED_DEFAULT_NAMES
        .iter()
        .find(|(_, retired)| *retired == name)?;
    let id = dev_service_id(workspace, suffix);
    defaults.iter().find(|d| d.id == id)
}

/// Generate a deterministic dev service ID based on workspace path and service name.
///
/// Uses UUID v5 (SHA-1 name-based) which is stable across Rust versions,
/// unlike `DefaultHasher` whose output can change between releases.
fn dev_service_id(workspace: &Path, suffix: &str) -> String {
    use uuid::Uuid;
    // Use the DNS namespace as a base; the actual uniqueness comes from the name string.
    let name = format!("{}\0{}", workspace.to_string_lossy(), suffix);
    Uuid::new_v5(&Uuid::NAMESPACE_DNS, name.as_bytes()).to_string()
}

/// Generate default dev-mode ProcessConfigs for the qontinui stack.
///
/// Returns configs for:
/// - Docker services (start_group 0, port 6379, the web compose's Redis)
/// - Backend / FastAPI (start_group 1, port 8000)
/// - Frontend / Next.js (start_group 1, port 3001)
/// - Embedding service (start_group 2, port 8001), when the runner's embedding
///   server script exists
///
/// All configs have `auto_start: true`. All but the embedding service are
/// `dev_only: true`; embeddings are needed in production too.
pub fn get_default_dev_services(workspace: &Path) -> Vec<ProcessConfig> {
    let web_dir = workspace.join("qontinui-web");
    let backend_dir = web_dir.join("backend");
    let frontend_dir = web_dir.join("frontend");

    let mut services = Vec::new();

    // Docker services: what the web compose runs, Redis and the object store.
    // The health check probes the port that compose publishes for Redis.
    if web_dir.join("docker-compose.yml").exists() {
        services.push(ProcessConfig {
            id: dev_service_id(workspace, DOCKER_SERVICE_ID_SUFFIX),
            name: "Docker Services (Redis, object store)".to_string(),
            command: "docker".to_string(),
            args: vec!["compose".to_string(), "up".to_string(), "-d".to_string()],
            cwd: web_dir.to_string_lossy().to_string(),
            env: HashMap::new(),
            health_port: Some(6379),
            parser: ParserType::Generic,
            auto_start: true,
            category: "infrastructure".to_string(),
            buffer_size: 2000,
            enabled: true,
            ignore_patterns: vec![],
            start_group: 0,
            dev_only: true,
            rebuild_enabled: false,
            build_command: None,
            build_args: vec![],
        });
    }

    // Backend (FastAPI)
    if backend_dir.join("pyproject.toml").exists() {
        services.push(ProcessConfig {
            id: dev_service_id(workspace, BACKEND_SERVICE_ID_SUFFIX),
            name: "Backend (FastAPI)".to_string(),
            command: "poetry".to_string(),
            args: vec![
                "run".to_string(),
                "python".to_string(),
                "run.py".to_string(),
            ],
            cwd: backend_dir.to_string_lossy().to_string(),
            env: HashMap::new(),
            health_port: Some(8000),
            parser: ParserType::Python,
            auto_start: true,
            category: "backend".to_string(),
            buffer_size: 2000,
            enabled: true,
            ignore_patterns: vec![],
            start_group: 1,
            dev_only: true,
            rebuild_enabled: true,
            build_command: Some("poetry".to_string()),
            build_args: vec!["install".to_string()],
        });
    }

    // Frontend (Next.js)
    if frontend_dir.join("package.json").exists() {
        let mut env = HashMap::new();
        // Set TEMP/TMP to workspace .temp to avoid C drive issues on Windows
        let temp_dir = workspace.join(".temp");
        env.insert("TEMP".to_string(), temp_dir.to_string_lossy().to_string());
        env.insert("TMP".to_string(), temp_dir.to_string_lossy().to_string());

        // Use `npx next dev` rather than `npm run dev`: npx resolves the
        // project-local Next.js binary from `node_modules/.bin` directly,
        // independent of whether the spawning shell has populated PATH with
        // the project's `node_modules/.bin`. Tauri's process_capture spawn
        // path doesn't run the `npm run` PATH-injection lifecycle reliably
        // on all hosts, so `npm run dev` was failing with `next: ENOENT`
        // when the user POST'd `/processes/frontend/restart`.
        //
        // `--port 3001` pins the listener to the port the runner's UI Bridge
        // proxy + supervisor health watchers expect (see `health_port` below
        // and the hard-coded `localhost:3001` references in
        // `executor::url_lock` and `commands::web_integration`). Without it,
        // `next dev` defaults to 3000 and every health check + proxy hop
        // misses.
        //
        // `--hostname 0.0.0.0` lets the runner (and, in container/WSL setups,
        // other hosts on the bridge) reach the dev server; the Next.js
        // default of `localhost` rejects non-loopback peers.
        //
        // Neither these args nor `build_args` name a bundler: the spawn adds
        // the `--webpack` / `--turbopack` the app's own `dev` / `build` script
        // passes (`mirror_next_bundler_flag`), so it follows the app's
        // `package.json` without a stored-config migration.
        services.push(ProcessConfig {
            id: dev_service_id(workspace, FRONTEND_SERVICE_ID_SUFFIX),
            name: "Frontend (Next.js)".to_string(),
            command: "npx".to_string(),
            args: vec![
                "next".to_string(),
                "dev".to_string(),
                "--port".to_string(),
                "3001".to_string(),
                "--hostname".to_string(),
                "0.0.0.0".to_string(),
            ],
            cwd: frontend_dir.to_string_lossy().to_string(),
            env,
            health_port: Some(3001),
            parser: ParserType::JavaScript,
            auto_start: true,
            category: "frontend".to_string(),
            buffer_size: 2000,
            enabled: true,
            ignore_patterns: vec![],
            start_group: 1,
            dev_only: true,
            rebuild_enabled: true,
            build_command: Some("npx".to_string()),
            build_args: vec!["next".to_string(), "build".to_string()],
        });
    }

    // Embedding service (MiniLM-L6-v2 on port 8001)
    // Standalone FastAPI server used by the runner's EmbeddingClient for
    // hybrid search and knowledge graph embeddings.
    let runner_dir = workspace.join("qontinui-runner");
    let embedding_script = runner_dir.join("python-bridge").join("embedding_server.py");
    if embedding_script.exists() {
        services.push(ProcessConfig {
            id: dev_service_id(workspace, EMBEDDING_SERVICE_ID_SUFFIX),
            name: "Embedding Service (MiniLM-L6-v2)".to_string(),
            // Launch under Poetry (like the backend service above), NOT bare
            // `python`. uvicorn/fastapi/pydantic/sentence-transformers and the
            // qontinui package are declared in python-bridge/pyproject.toml and
            // live in that Poetry env (fastapi + uvicorn directly;
            // sentence-transformers via the qontinui `embeddings` extra) — NOT
            // in the system interpreter that bare `python` resolves to. So
            // `python embedding_server.py` dies at import with
            // `ModuleNotFoundError: No module named 'uvicorn'`, never binds
            // 8001, and the runner reports derived_status=degraded. `poetry
            // run` (cwd = python-bridge, which owns the pyproject/poetry.lock)
            // resolves the right interpreter. NOTE: `build_command` below runs
            // `poetry install`, which only provisions these because they're
            // declared in pyproject — keep them declared there, not assumed.
            command: "poetry".to_string(),
            args: vec![
                "run".to_string(),
                "python".to_string(),
                embedding_script.to_string_lossy().to_string(),
            ],
            cwd: runner_dir
                .join("python-bridge")
                .to_string_lossy()
                .to_string(),
            env: HashMap::new(),
            health_port: Some(EMBEDDING_PORT),
            parser: ParserType::Python,
            auto_start: true,
            category: "infrastructure".to_string(),
            buffer_size: 2000,
            enabled: true,
            ignore_patterns: vec![],
            // start_group 2: after backend (group 1) so the qontinui package
            // and its sentence-transformers dependency are available.
            start_group: 2,
            dev_only: false, // embeddings are needed in production too
            // Provision the python-bridge Poetry env on rebuild, mirroring the
            // backend service's `poetry install`.
            rebuild_enabled: true,
            build_command: Some("poetry".to_string()),
            build_args: vec!["install".to_string()],
        });
    }

    services
}

/// Give the stored embedding service its default `dev_only`, and touch nothing
/// else. Returns `true` when an entry changed, so the caller can persist it.
///
/// Runs on every boot, not only in dev mode: the setup wizard used to save
/// every service as `dev_only: true`, which left a production runner with no
/// embedder and nothing to repair it. Only the entry carrying this workspace's
/// canonical embedding id is corrected — an embedding service the user defined
/// is theirs.
pub fn correct_embedding_dev_only(configs: &mut [ProcessConfig], workspace: &Path) -> bool {
    let id = dev_service_id(workspace, EMBEDDING_SERVICE_ID_SUFFIX);
    let Some(default) = get_default_dev_services(workspace)
        .into_iter()
        .find(|d| d.id == id)
    else {
        return false;
    };
    let mut changed = false;
    for config in configs.iter_mut().filter(|c| c.id == id) {
        if config.dev_only != default.dev_only {
            config.dev_only = default.dev_only;
            changed = true;
        }
    }
    changed
}

/// Whether this boot registers `config`: enabled, and not a dev-only service on
/// a production runner.
pub fn registers_at_boot(config: &ProcessConfig, is_dev: bool) -> bool {
    config.enabled && (is_dev || !config.dev_only)
}

/// Check if any existing managed processes already cover a given health port
/// with auto_start enabled (i.e., they will actually start).
fn port_has_auto_start(existing: &[ProcessConfig], port: u16) -> bool {
    existing
        .iter()
        .any(|p| p.health_port == Some(port) && p.enabled && p.auto_start)
}

/// Get dev services that are not already covered by user-configured processes.
///
/// This prevents duplicating services the user has already manually configured.
pub fn get_missing_dev_services(
    workspace: &Path,
    existing: &[ProcessConfig],
) -> Vec<ProcessConfig> {
    get_default_dev_services(workspace)
        .into_iter()
        .filter(|svc| {
            if let Some(port) = svc.health_port {
                // Only skip if an existing config for this port already has auto_start
                !port_has_auto_start(existing, port)
            } else {
                // No health port — check by dev service ID
                !existing.iter().any(|p| p.id == svc.id)
            }
        })
        .collect()
}

/// Sync user configs to dev-service defaults and dedupe duplicate configs on
/// dev-service ports.
///
/// Two responsibilities, run in order:
///
/// 1. **Sync:** for every enabled config that is a dev-service default's
///    canonical entry (its deterministic UUID v5 id), that still wears a name
///    the default used to carry (`RETIRED_DEFAULT_NAMES`, which finds an entry
///    stored under an id minted from another spelling of the workspace root),
///    or whose `health_port` matches a dev-service default, overwrite the launch-critical fields
///    (`command/args/cwd/env/health_port/start_group/dev_only/auto_start/
///    build_command/build_args`) with the current default. This keeps stale
///    user entries — old commands like `python -m uvicorn main:app` pointing
///    at files that no longer exist — aligned with whatever
///    `get_default_dev_services` says today. Per project stance (no external
///    users yet, dev mode), silent sync is preferred to leaving broken configs
///    in place. Matching the canonical entry by id first is what lets it
///    follow its default when the default's own port moves: matched by port
///    alone, it would keep probing the old port while
///    `get_missing_dev_services` injected the default a second time under the
///    same id. User-only fields (`id`, `name`, `buffer_size`,
///    `ignore_patterns`, `rebuild_enabled`) are preserved, except that a name
///    in `RETIRED_DEFAULT_NAMES` that this default carried (one the runner
///    gave, not the user) becomes the default's current name. Matching by
///    port takes any enabled entry on a default's port for that default, the
///    user's own included: an entry of the user's on 6379 is synced to the
///    Docker default, as one on 5432 was before that default moved.
///
/// 2. **Dedupe:** for each dev-service port, collapse to a single config.
///    Prefer the canonical dev-service entry (deterministic UUID v5) when
///    present; otherwise keep the first match. All other enabled configs on
///    that port are dropped — two configs racing for the same port end up
///    with one failing `EADDRINUSE`, which is the exact symptom that made us
///    write this pass.
///
/// Returns `true` if anything was mutated so the caller can persist.
pub fn upgrade_and_dedupe_configs(configs: &mut Vec<ProcessConfig>, workspace: &Path) -> bool {
    let defaults = get_default_dev_services(workspace);
    let mut changed = false;

    for config in configs.iter_mut() {
        if !config.enabled {
            continue;
        }
        let Some(dev_default) = defaults
            .iter()
            .find(|d| d.id == config.id)
            .or_else(|| retired_name_owner(&defaults, workspace, &config.name))
            .or_else(|| {
                config
                    .health_port
                    .and_then(|port| defaults.iter().find(|d| d.health_port == Some(port)))
            })
        else {
            continue;
        };

        let differs = config.command != dev_default.command
            || config.args != dev_default.args
            || config.cwd != dev_default.cwd
            || config.env != dev_default.env
            || config.health_port != dev_default.health_port
            || config.start_group != dev_default.start_group
            || config.dev_only != dev_default.dev_only
            || config.auto_start != dev_default.auto_start
            || config.build_command != dev_default.build_command
            || config.build_args != dev_default.build_args;

        if differs {
            info!(
                "Dev-mode: syncing config '{}' (port {:?}) to dev-service defaults -> command='{}', port={:?}, start_group={}, dev_only={}, auto_start={}",
                config.name,
                config.health_port,
                dev_default.command,
                dev_default.health_port,
                dev_default.start_group,
                dev_default.dev_only,
                dev_default.auto_start
            );
            config.command = dev_default.command.clone();
            config.args = dev_default.args.clone();
            config.cwd = dev_default.cwd.clone();
            config.env = dev_default.env.clone();
            config.health_port = dev_default.health_port;
            config.start_group = dev_default.start_group;
            config.dev_only = dev_default.dev_only;
            config.auto_start = dev_default.auto_start;
            config.build_command = dev_default.build_command.clone();
            config.build_args = dev_default.build_args.clone();
            changed = true;
        }

        if config.name != dev_default.name
            && retired_name_owner(&defaults, workspace, &config.name)
                .is_some_and(|owner| owner.id == dev_default.id)
        {
            info!(
                "Dev-mode: renaming '{}' to its default's current name '{}'",
                config.name, dev_default.name
            );
            config.name = dev_default.name.clone();
            changed = true;
        }
    }

    for default in &defaults {
        let Some(port) = default.health_port else {
            continue;
        };
        let matches: Vec<usize> = configs
            .iter()
            .enumerate()
            .filter(|(_, c)| c.health_port == Some(port) && c.enabled)
            .map(|(i, _)| i)
            .collect();
        if matches.len() <= 1 {
            continue;
        }
        let keep_idx = matches
            .iter()
            .copied()
            .find(|&i| configs[i].id == default.id)
            .unwrap_or(matches[0]);
        let removed_names: Vec<String> = matches
            .iter()
            .filter(|&&i| i != keep_idx)
            .map(|&i| configs[i].name.clone())
            .collect();
        info!(
            "Dev-mode: deduping port {} -> keeping '{}', removing {:?}",
            port, configs[keep_idx].name, removed_names
        );
        let mut to_remove: Vec<usize> = matches.into_iter().filter(|&i| i != keep_idx).collect();
        to_remove.sort_by(|a, b| b.cmp(a));
        for i in to_remove {
            configs.remove(i);
        }
        changed = true;
    }

    changed
}

/// The Next.js bundler flags a `package.json` script may pass to `next dev`
/// or `next build`.
const NEXT_BUNDLER_FLAGS: [&str; 2] = ["--webpack", "--turbopack"];

/// Mirror the bundler flag a Next.js app's own `package.json` script declares
/// onto a spawn of `npx next dev` or `npx next build`.
///
/// The runner's frontend service runs `npx next dev` and `npx next build`
/// itself, not the app's `dev` / `build` scripts, so a `--webpack` or
/// `--turbopack` those scripts pass would otherwise never reach the spawn. This
/// reads `<cwd>/package.json`, takes the script for the same subcommand
/// (`scripts.dev` or `scripts.build`), finds its `&&` segment that runs
/// `next <subcommand>`, and when that segment carries one of the two flags,
/// returns `args` with that flag inserted directly after the subcommand.
///
/// It acts only when `command` is `npx` (in any case, with a `.cmd` or `.exe`
/// suffix stripped, and with or without a directory), `args` start with
/// `next dev` or `next build`, and `args` hold
/// neither flag already. In every other case it returns `args` unchanged; an
/// unreadable or unparseable `package.json`, or a missing script, also logs a
/// warning naming the path.
///
/// Both spawn paths call it (`ManagedProcess::build_command` and
/// `ProcessCaptureManager::run_build_command`) and read the file each time, so
/// a `package.json` change reaches a service at its next (re)start, and neither
/// the defaults nor the stored configs carry the flag.
pub(crate) fn mirror_next_bundler_flag(cwd: &Path, command: &str, args: &[String]) -> Vec<String> {
    // A path-qualified npx, or `npx.exe`, is the same program.
    let program = Path::new(command)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(command)
        .to_ascii_lowercase();
    let stem = program
        .strip_suffix(".cmd")
        .or_else(|| program.strip_suffix(".exe"))
        .unwrap_or(&program);
    if stem != "npx" {
        return args.to_vec();
    }
    let subcommand = match args {
        [next, sub, ..] if next == "next" && (sub == "dev" || sub == "build") => sub.as_str(),
        _ => return args.to_vec(),
    };
    if args
        .iter()
        .any(|arg| NEXT_BUNDLER_FLAGS.contains(&arg.as_str()))
    {
        return args.to_vec();
    }

    let manifest = cwd.join("package.json");
    let text = match std::fs::read_to_string(&manifest) {
        Ok(text) => text,
        Err(e) => {
            warn!(
                "Dev-mode: cannot read {} to mirror its `next {}` bundler flag: {}",
                manifest.display(),
                subcommand,
                e
            );
            return args.to_vec();
        }
    };
    let package: serde_json::Value = match serde_json::from_str(&text) {
        Ok(package) => package,
        Err(e) => {
            warn!(
                "Dev-mode: cannot parse {} to mirror its `next {}` bundler flag: {}",
                manifest.display(),
                subcommand,
                e
            );
            return args.to_vec();
        }
    };
    let Some(script) = package
        .get("scripts")
        .and_then(|scripts| scripts.get(subcommand))
        .and_then(|script| script.as_str())
    else {
        warn!(
            "Dev-mode: {} has no `scripts.{}` to mirror a `next {}` bundler flag from",
            manifest.display(),
            subcommand,
            subcommand
        );
        return args.to_vec();
    };

    let flag = script
        .split("&&")
        .map(|segment| segment.split_whitespace().collect::<Vec<_>>())
        .find(|tokens| {
            tokens
                .windows(2)
                .any(|pair| pair[0] == "next" && pair[1] == subcommand)
        })
        .and_then(|tokens| {
            tokens
                .into_iter()
                .find(|token| NEXT_BUNDLER_FLAGS.contains(token))
        });

    let mut mirrored = args.to_vec();
    if let Some(flag) = flag {
        mirrored.insert(2, flag.to_string());
    }
    mirrored
}

/// Check if the current environment is development mode.
pub fn is_dev_mode() -> bool {
    crate::runtime_env::detect_environment() == "development"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use tempfile::TempDir;

    /// Build a minimal qontinui workspace skeleton so the dev-service
    /// existence checks (`docker-compose.yml`, `pyproject.toml`,
    /// `frontend/package.json`) all match and the corresponding
    /// ProcessConfigs get emitted.
    fn make_workspace() -> TempDir {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let web = root.join("qontinui-web");
        let backend = web.join("backend");
        let frontend = web.join("frontend");
        fs::create_dir_all(&backend).unwrap();
        fs::create_dir_all(&frontend).unwrap();
        let python_bridge = root.join("qontinui-runner").join("python-bridge");
        fs::create_dir_all(&python_bridge).unwrap();
        fs::write(web.join("docker-compose.yml"), "services: {}\n").unwrap();
        fs::write(backend.join("pyproject.toml"), "[project]\n").unwrap();
        fs::write(frontend.join("package.json"), "{}\n").unwrap();
        // Embedding service is only emitted when this script exists.
        fs::write(python_bridge.join("embedding_server.py"), "# stub\n").unwrap();
        tmp
    }

    /// The services as the setup wizard used to store them: every one
    /// `dev_only`, the embedding service included.
    fn stored_by_the_old_wizard(ws: &Path) -> Vec<ProcessConfig> {
        let mut stored = get_default_dev_services(ws);
        for config in &mut stored {
            config.dev_only = true;
        }
        stored
    }

    /// The names a boot registers, in the order they are stored.
    fn registered(configs: &[ProcessConfig], is_dev: bool) -> Vec<&str> {
        configs
            .iter()
            .filter(|c| registers_at_boot(c, is_dev))
            .map(|c| c.name.as_str())
            .collect()
    }

    #[test]
    fn a_production_boot_registers_an_embedding_service_stored_as_dev_only() {
        let tmp = make_workspace();
        let mut configs = stored_by_the_old_wizard(tmp.path());
        assert!(registered(&configs, false).is_empty());

        assert!(correct_embedding_dev_only(&mut configs, tmp.path()));
        assert_eq!(
            registered(&configs, false),
            ["Embedding Service (MiniLM-L6-v2)"],
            "the other dev services stay out of a production boot"
        );
        assert!(
            !correct_embedding_dev_only(&mut configs, tmp.path()),
            "nothing left to persist on the next boot"
        );
    }

    #[test]
    fn the_embedding_correction_changes_only_that_field_of_that_service() {
        let tmp = make_workspace();
        let id = dev_service_id(tmp.path(), EMBEDDING_SERVICE_ID_SUFFIX);
        let mut configs = stored_by_the_old_wizard(tmp.path());
        for config in &mut configs {
            // Settings of the user's that must survive.
            config.auto_start = false;
            config.args.push("--mine".to_string());
        }
        // An embedding service the user defined, on the same port.
        let mut own = configs.iter().find(|c| c.id == id).unwrap().clone();
        own.id = "user-defined".to_string();
        configs.push(own);

        let mut expected = configs.clone();
        expected.iter_mut().find(|c| c.id == id).unwrap().dev_only = false;
        correct_embedding_dev_only(&mut configs, tmp.path());
        assert_eq!(
            serde_json::to_value(&configs).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
    }

    /// The frontend entry, as `get_default_dev_services` emits it for `ws`.
    fn frontend_default(ws: &Path) -> ProcessConfig {
        get_default_dev_services(ws)
            .into_iter()
            .find(|s| s.id == dev_service_id(ws, FRONTEND_SERVICE_ID_SUFFIX))
            .expect("the frontend entry is emitted when frontend/package.json exists")
    }

    /// The frontend entry's dev args (`Dev`) or build args (`Build`) as stored,
    /// and as `mirror_next_bundler_flag` returns them once the frontend's
    /// `package.json` holds `package_json` (`None` deletes the file).
    fn mirror_frontend(package_json: Option<&str>, spawn: Spawn) -> (Vec<String>, Vec<String>) {
        let tmp = make_workspace();
        let frontend = frontend_default(tmp.path());
        let manifest = Path::new(&frontend.cwd).join("package.json");
        match package_json {
            Some(text) => fs::write(&manifest, text).unwrap(),
            None => fs::remove_file(&manifest).unwrap(),
        }
        let (command, args) = match spawn {
            Spawn::Dev => (frontend.command.clone(), frontend.args.clone()),
            Spawn::Build => (
                frontend
                    .build_command
                    .clone()
                    .expect("the frontend entry has a build command"),
                frontend.build_args.clone(),
            ),
        };
        let mirrored = mirror_next_bundler_flag(Path::new(&frontend.cwd), &command, &args);
        (args, mirrored)
    }

    #[derive(Clone, Copy)]
    enum Spawn {
        Dev,
        Build,
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    /// Web's `dev` script passing `--webpack` puts it directly after
    /// `next dev` in the frontend's dev spawn.
    #[test]
    fn dev_script_webpack_flag_reaches_the_dev_spawn() {
        let (_, mirrored) = mirror_frontend(
            Some(r#"{"scripts":{"dev":"next dev --webpack --port 3001 --hostname 0.0.0.0"}}"#),
            Spawn::Dev,
        );
        assert_eq!(
            mirrored,
            strings(&[
                "next",
                "dev",
                "--webpack",
                "--port",
                "3001",
                "--hostname",
                "0.0.0.0"
            ])
        );
    }

    /// Web's composite `build` script: the flag comes from the `&&` segment
    /// that runs `next build`.
    #[test]
    fn composite_build_script_flag_reaches_the_build_spawn() {
        let (_, mirrored) = mirror_frontend(
            Some(
                r#"{"scripts":{"build":"node scripts/inject-build-id.mjs pre && next build --webpack && node scripts/inject-build-id.mjs post"}}"#,
            ),
            Spawn::Build,
        );
        assert_eq!(mirrored, strings(&["next", "build", "--webpack"]));
    }

    #[test]
    fn scripts_without_a_bundler_flag_leave_the_args_unchanged() {
        let package = r#"{"scripts":{
            "dev":"next dev --port 3001 --hostname 0.0.0.0",
            "build":"node scripts/inject-build-id.mjs pre && next build && node scripts/inject-build-id.mjs post"}}"#;
        for spawn in [Spawn::Dev, Spawn::Build] {
            let (stored, mirrored) = mirror_frontend(Some(package), spawn);
            assert_eq!(mirrored, stored);
        }
    }

    #[test]
    fn turbopack_flag_is_mirrored() {
        let (_, mirrored) = mirror_frontend(
            Some(r#"{"scripts":{"dev":"next dev --turbopack --port 3001"}}"#),
            Spawn::Dev,
        );
        assert_eq!(
            mirrored,
            strings(&[
                "next",
                "dev",
                "--turbopack",
                "--port",
                "3001",
                "--hostname",
                "0.0.0.0"
            ])
        );
    }

    /// Args that already name a bundler are left alone: the flag is not
    /// added twice, and a different one is not added beside it.
    #[test]
    fn a_bundler_flag_already_in_the_args_is_not_added_again() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::write(
            tmp.path().join("package.json"),
            r#"{"scripts":{"dev":"next dev --webpack"}}"#,
        )
        .unwrap();
        for args in [
            strings(&["next", "dev", "--webpack", "--port", "3001"]),
            strings(&["next", "dev", "--port", "3001", "--turbopack"]),
        ] {
            assert_eq!(mirror_next_bundler_flag(tmp.path(), "npx", &args), args);
        }
    }

    #[test]
    fn a_missing_or_garbled_package_json_or_script_leaves_the_args_unchanged() {
        for package_json in [
            None,
            Some("{ not json"),
            Some(r#"{"scripts":{"lint":"next lint"}}"#),
        ] {
            for spawn in [Spawn::Dev, Spawn::Build] {
                let (stored, mirrored) = mirror_frontend(package_json, spawn);
                assert_eq!(mirrored, stored, "package.json {package_json:?}");
            }
        }
    }

    /// Only an `npx` spawn (any case, `.cmd` stripped) of `next dev` or
    /// `next build` is mirrored.
    #[test]
    fn only_an_npx_next_dev_or_build_spawn_is_mirrored() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::write(
            tmp.path().join("package.json"),
            r#"{"scripts":{"dev":"next dev --webpack","start":"next start --webpack"}}"#,
        )
        .unwrap();
        let dev = strings(&["next", "dev"]);
        assert_eq!(
            mirror_next_bundler_flag(tmp.path(), "NPX.cmd", &dev),
            strings(&["next", "dev", "--webpack"])
        );
        let with_flag = strings(&["next", "dev", "--webpack"]);
        for npx in ["npx.exe", "nodejs/npx.cmd", "/usr/local/bin/npx"] {
            assert_eq!(
                mirror_next_bundler_flag(tmp.path(), npx, &dev),
                with_flag,
                "{npx}"
            );
        }
        assert_eq!(mirror_next_bundler_flag(tmp.path(), "npm", &dev), dev);
        assert_eq!(
            mirror_next_bundler_flag(tmp.path(), "bin/npx-wrapper", &dev),
            dev
        );
        let start = strings(&["next", "start"]);
        assert_eq!(mirror_next_bundler_flag(tmp.path(), "npx", &start), start);
    }

    /// The embedding service MUST launch under Poetry, not bare `python`. Its
    /// deps (uvicorn/fastapi/sentence-transformers + the qontinui package) live
    /// in the python-bridge Poetry env; bare `python` resolves to the system
    /// interpreter, which lacks them — the service then dies at import and never
    /// binds 8001 (runner goes derived_status=degraded). Mirrors the backend.
    #[test]
    fn embedding_service_uses_poetry() {
        let tmp = make_workspace();
        let services = get_default_dev_services(tmp.path());

        let embedding = services
            .iter()
            .find(|s| s.health_port == Some(8001))
            .expect("embedding dev service should be emitted when embedding_server.py exists");

        assert_eq!(
            embedding.command, "poetry",
            "embedding service must launch via poetry, not bare python; got {:?}",
            embedding.command
        );
        // `poetry run python <script>` — run/python must precede the script path.
        assert_eq!(embedding.args.first().map(String::as_str), Some("run"));
        assert_eq!(embedding.args.get(1).map(String::as_str), Some("python"));
        assert!(
            embedding
                .args
                .last()
                .is_some_and(|a| a.ends_with("embedding_server.py")),
            "last arg must be the embedding_server.py path; got {:?}",
            embedding.args
        );
    }

    /// The frontend dev server MUST be told to listen on 3001 — Next's
    /// default is 3000, but the runner's UI Bridge proxy, supervisor
    /// watchers, and `health_port` on this very ProcessConfig all assume
    /// 3001. Bind hostname to 0.0.0.0 so the runner host (and any peer
    /// across a WSL/container bridge) can reach it.
    #[test]
    fn frontend_port_set() {
        let tmp = make_workspace();
        let services = get_default_dev_services(tmp.path());

        let frontend = services
            .iter()
            .find(|s| s.health_port == Some(3001))
            .expect(
                "frontend dev service should be emitted for a workspace with frontend/package.json",
            );

        assert_eq!(frontend.command, "npx");
        assert!(
            frontend.args.iter().any(|a| a == "--port")
                && frontend.args.iter().any(|a| a == "3001"),
            "frontend args must include `--port 3001`; got {:?}",
            frontend.args
        );
        assert!(
            frontend.args.iter().any(|a| a == "--hostname")
                && frontend.args.iter().any(|a| a == "0.0.0.0"),
            "frontend args must include `--hostname 0.0.0.0`; got {:?}",
            frontend.args
        );
        // Sanity: the port literal must immediately follow `--port` so Next
        // parses it as the flag's value, not as a positional directory.
        let port_idx = frontend
            .args
            .iter()
            .position(|a| a == "--port")
            .expect("--port present");
        assert_eq!(
            frontend.args.get(port_idx + 1).map(String::as_str),
            Some("3001")
        );
        let host_idx = frontend
            .args
            .iter()
            .position(|a| a == "--hostname")
            .expect("--hostname present");
        assert_eq!(
            frontend.args.get(host_idx + 1).map(String::as_str),
            Some("0.0.0.0")
        );
    }

    /// The Docker entry, as `get_default_dev_services` emits it for `ws`.
    fn docker_default(ws: &Path) -> ProcessConfig {
        get_default_dev_services(ws)
            .into_iter()
            .find(|s| s.id == dev_service_id(ws, DOCKER_SERVICE_ID_SUFFIX))
            .expect("the Docker entry is emitted when qontinui-web/docker-compose.yml exists")
    }

    /// The fixed host ports each service of a compose document publishes:
    /// every `ports` entry, in the short form (`[IP:]HOST:CONTAINER[/proto]`)
    /// or the long form (`published`). An entry with no fixed host port
    /// publishes none.
    fn compose_published_host_ports(
        compose: &serde_yaml::Value,
    ) -> BTreeMap<String, BTreeSet<u16>> {
        let mut published = BTreeMap::new();
        let Some(services) = compose.get("services").and_then(|s| s.as_mapping()) else {
            return published;
        };
        for (name, service) in services {
            let Some(name) = name.as_str() else {
                continue;
            };
            let ports: &mut BTreeSet<u16> = published.entry(name.to_string()).or_default();
            let Some(entries) = service.get("ports").and_then(|p| p.as_sequence()) else {
                continue;
            };
            for entry in entries {
                let host_port = match entry {
                    serde_yaml::Value::String(short) => {
                        let mapping = short.split('/').next().unwrap_or(short);
                        let parts: Vec<&str> = mapping.split(':').collect();
                        match parts.as_slice() {
                            [host, _container] => host.parse().ok(),
                            [_ip, host, _container] => host.parse().ok(),
                            _ => None,
                        }
                    }
                    serde_yaml::Value::Mapping(_) => entry.get("published").and_then(|p| {
                        p.as_u64()
                            .and_then(|n| u16::try_from(n).ok())
                            .or_else(|| p.as_str().and_then(|s| s.parse().ok()))
                    }),
                    _ => None,
                };
                ports.extend(host_port);
            }
        }
        published
    }

    /// The Docker entry's health check must probe the port the web compose
    /// publishes for Redis, or for its object store when it runs no Redis. It
    /// probed 5432 after that compose had stopped running Postgres, so its
    /// badge reported whatever else held 5432.
    ///
    /// The compose comes from a fixture: the services of qontinui-web's
    /// `docker-compose.yml` at `44d7cf105` (blob `8906f918`) and the `ports`
    /// entries each declares, copied verbatim. Re-copy them when the web
    /// compose's services or published ports change.
    #[test]
    fn docker_entry_probes_a_port_the_web_compose_publishes() {
        let compose: serde_yaml::Value = serde_yaml::from_str(include_str!(
            "dev_services/fixtures/qontinui-web-docker-compose.yml"
        ))
        .expect("the web compose fixture parses as YAML");
        let published = compose_published_host_ports(&compose);
        let expected = published
            .get("redis")
            .filter(|ports| !ports.is_empty())
            .or_else(|| published.get("object-store"))
            .filter(|ports| !ports.is_empty())
            .expect("the web compose publishes a port for Redis or for its object store");

        let tmp = make_workspace();
        let port = docker_default(tmp.path())
            .health_port
            .expect("the Docker entry probes a port");
        assert!(
            expected.contains(&port),
            "the Docker entry probes port {port}, not the one the web compose publishes for \
             Redis or its object store (per service: {published:?})"
        );
    }

    /// The canonical Docker entry as a box persisted it under the old default:
    /// the old name, and a probe port no current default uses (5432 on a real
    /// box; port 1 stands for it, so the test does not depend on which port the
    /// default probes now).
    fn stored_under_the_old_default(ws: &Path, name: &str) -> ProcessConfig {
        let mut stored = docker_default(ws);
        stored.name = name.to_string();
        stored.health_port = Some(1);
        stored
    }

    /// A stored canonical entry follows its default's moved port, and its
    /// runner-given name, instead of keeping the stale probe while the default
    /// is injected a second time under the same id.
    #[test]
    fn stored_docker_entry_follows_its_default_port_and_retired_name() {
        let tmp = make_workspace();
        let ws = tmp.path();
        let default = docker_default(ws);
        let mut configs = vec![stored_under_the_old_default(
            ws,
            "Docker Services (PostgreSQL, Redis, MinIO)",
        )];

        assert!(
            upgrade_and_dedupe_configs(&mut configs, ws),
            "the stale entry must be upgraded and persisted"
        );
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].health_port, default.health_port);
        assert_eq!(configs[0].name, default.name);
        assert!(
            get_missing_dev_services(ws, &configs)
                .iter()
                .all(|s| s.id != default.id),
            "the Docker default must not be injected again under the id the stored entry holds"
        );
        assert!(
            !upgrade_and_dedupe_configs(&mut configs, ws),
            "a second upgrade must find nothing left to change"
        );
    }

    /// A stored Docker entry whose id was minted from another spelling of the
    /// workspace root: the canonical id does not find it and its old probe
    /// port matches no default, so only the runner-given name it still wears
    /// ties it to its default.
    #[test]
    fn stored_docker_entry_under_a_foreign_id_follows_its_retired_name() {
        let tmp = make_workspace();
        let ws = tmp.path();
        let default = docker_default(ws);
        let mut stored =
            stored_under_the_old_default(ws, "Docker Services (PostgreSQL, Redis, MinIO)");
        stored.id = dev_service_id(Path::new("another-root-spelling"), DOCKER_SERVICE_ID_SUFFIX);
        let mut configs = vec![stored];

        assert!(upgrade_and_dedupe_configs(&mut configs, ws));
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].health_port, default.health_port);
        assert_eq!(configs[0].name, default.name);
        assert!(
            get_missing_dev_services(ws, &configs)
                .iter()
                .all(|s| s.health_port != default.health_port),
            "the Docker default must not be injected beside the entry that now probes its port"
        );
    }

    /// A retired name ties an entry to the default that carried it, even when
    /// the entry probes another default's port.
    #[test]
    fn a_retired_name_wins_over_another_defaults_port() {
        let tmp = make_workspace();
        let ws = tmp.path();
        let default = docker_default(ws);
        let backend_port = get_default_dev_services(ws)
            .into_iter()
            .find(|s| s.id == dev_service_id(ws, BACKEND_SERVICE_ID_SUFFIX))
            .and_then(|s| s.health_port)
            .expect("the backend entry probes a port");
        let mut stored =
            stored_under_the_old_default(ws, "Docker Services (PostgreSQL, Redis, MinIO)");
        stored.id = dev_service_id(Path::new("another-root-spelling"), DOCKER_SERVICE_ID_SUFFIX);
        stored.health_port = Some(backend_port);
        let mut configs = vec![stored];

        assert!(upgrade_and_dedupe_configs(&mut configs, ws));
        assert_eq!(configs[0].command, default.command);
        assert_eq!(configs[0].health_port, default.health_port);
        assert_eq!(configs[0].name, default.name);
    }

    /// A name the user gave the canonical entry is the user's: only the port
    /// moves.
    #[test]
    fn renamed_stored_docker_entry_keeps_its_name_and_follows_the_port() {
        let tmp = make_workspace();
        let ws = tmp.path();
        let default = docker_default(ws);
        let mut configs = vec![stored_under_the_old_default(ws, "My compose stack")];

        assert!(upgrade_and_dedupe_configs(&mut configs, ws));
        assert_eq!(configs[0].name, "My compose stack");
        assert_eq!(configs[0].health_port, default.health_port);
    }
}
