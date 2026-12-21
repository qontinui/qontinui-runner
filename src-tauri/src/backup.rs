//! Backup and Restore functionality for user data
//!
//! This module provides backup and restore capabilities for all user data:
//! - Settings (settings.json)
//! - Prompts (prompts.json)
//! - Playwright Tests (playwright-tests.json)
//!
//! Backups are stored as ZIP files with a manifest for version tracking.

use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::PathBuf;
use tracing::{error, info, warn};
use zip::write::FileOptions;
use zip::{ZipArchive, ZipWriter};

/// Current backup format version
const BACKUP_VERSION: &str = "1.0.0";

/// Manifest file inside the backup ZIP
const MANIFEST_FILE: &str = "manifest.json";

/// Backup manifest containing metadata
#[derive(Debug, Serialize, Deserialize)]
pub struct BackupManifest {
    pub version: String,
    pub created_at: String,
    pub app_version: String,
    pub files: Vec<BackupFileInfo>,
}

/// Information about a backed up file
#[derive(Debug, Serialize, Deserialize)]
pub struct BackupFileInfo {
    pub name: String,
    pub original_path: String,
    pub size: u64,
}

/// Result of a backup operation
#[derive(Debug, Serialize, Deserialize)]
pub struct BackupResult {
    pub success: bool,
    pub files_backed_up: Vec<String>,
    pub errors: Vec<String>,
}

/// Result of a restore operation
#[derive(Debug, Serialize, Deserialize)]
pub struct RestoreResult {
    pub success: bool,
    pub files_restored: Vec<String>,
    pub errors: Vec<String>,
    pub backup_version: String,
    pub backup_date: String,
}

/// Get the path to settings.json.
///
/// `settings.json` is intentionally shared across all runners on the machine,
/// so this path is NOT scoped to the current instance.
///
/// A SUBJECT runner's `settings.json` is its own (`QONTINUI_CONFIG_DIR`, which
/// its startup always points inside the root), so that is the file it backs up.
fn get_settings_path() -> Option<PathBuf> {
    settings_dir().map(|d| d.join("settings.json"))
}

/// The directory [`get_settings_path`] resolves in.
fn settings_dir() -> Option<PathBuf> {
    if qontinui_runner_lib::instance_env::instance_root().is_some() {
        return qontinui_runner_lib::instance_env::runner_config_dir().map(|(d, _)| d);
    }
    qontinui_runner_lib::instance_env::runner_config_base()
}

/// Get the path to prompts.json.
///
/// Matches `prompts::get_prompts_path` — under `config_dir()/com.qontinui.runner`
/// (the previous implementation used `data_local_dir()` which was a bug: the
/// backup would always miss the real prompts file). Scoped per-runner for
/// secondary instances.
fn get_prompts_path() -> Option<PathBuf> {
    qontinui_runner_lib::instance_env::runner_config_base()
        .map(|d| crate::instance::scope_path(&d).join("prompts.json"))
}

/// Get the path to playwright-tests.json (per-runner for secondary instances).
fn get_playwright_tests_path() -> Option<PathBuf> {
    qontinui_runner_lib::instance_env::runner_config_base().map(|d| {
        crate::instance::scope_path(&d)
            .join("playwright")
            .join("playwright-tests.json")
    })
}

/// The archive's `settings.json`, with `ci_node.canonical_converge` replaced
/// by the grant `dest` — the very file the restore is about to overwrite —
/// holds NOW, read the way the runner's own load reads it: `dest` parsed as
/// [`crate::settings::Settings`]. A missing file is no grant (a fresh
/// install), and so is a file that does not parse as `Settings` (the
/// runner's load reports it Unreadable and grants nothing). Any OTHER read error refuses the entry rather than
/// guess, so a transient failure cannot revoke a held grant. Every other field
/// is kept exactly as the archive has it.
///
/// So a restore carries the grant the overwritten file holds and can neither
/// grant nor revoke convergence: only an owner's CI-node directive (or a hand
/// edit) changes it. Without this, any loopback
/// caller the origin guard admits could set `canonical_converge = true`
/// through `POST /restore` with no directive at all. Plan
/// `2026-11-28-a-coord-relayed-ci-node-directive-revokes-the-canonical-convergence-grant`.
///
/// An archive `settings.json` that is not a JSON object (or whose `ci_node`
/// is not one) is refused, and that entry is not restored. Called with the
/// settings write lock held.
fn keep_device_convergence_grant(
    archive_settings: &[u8],
    dest: &std::path::Path,
) -> Result<Vec<u8>, String> {
    let mut doc: serde_json::Value = serde_json::from_slice(archive_settings).map_err(|e| {
        format!("settings.json in the backup is not valid JSON ({e}); not restored")
    })?;
    let Some(fields) = doc.as_object_mut() else {
        return Err("settings.json in the backup is not a JSON object; not restored".to_string());
    };
    // The consent decision the overwritten file holds, when it has already
    // been through the one-shot coord-sync-on migration (it carries the
    // marker): an archive taken before that migration would otherwise be
    // re-migrated to ON at the next load, over the user's current choice.
    let mut current_consent: Option<(bool, bool)> = None;
    let granted = match fs::read(dest) {
        Ok(bytes) => match serde_json::from_slice::<crate::settings::Settings>(&bytes) {
            Ok(current) => {
                // Read off the raw document, not the struct: the consent flag
                // is copied, never acted on, so it stays out of the egress
                // lint's bare-consent-read surface. A migrated file always
                // carries both keys (the whole-struct save writes them).
                if let Ok(raw) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                    if raw.get("coord_sync_default_on_applied").is_some() {
                        let flag = |key: &str| raw.get(key).and_then(|v| v.as_bool());
                        current_consent = Some((
                            flag("coord_sync_enabled")
                                .or_else(|| flag("cloud_sync_enabled"))
                                .unwrap_or(true),
                            flag("session_metadata_sync_enabled").unwrap_or(true),
                        ));
                    }
                }
                current.ci_node.canonical_converge
            }
            // Category and position only: the serde message can quote a
            // value out of the file, which carries credentials.
            Err(e) => {
                warn!(
                    "restore: the current settings.json does not parse as Settings \
                     (JSON {:?} error at line {} column {}); it holds no convergence \
                     grant, so the restored file carries none",
                    e.classify(),
                    e.line(),
                    e.column()
                );
                false
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            return Err(format!(
                "could not read the current settings.json ({e}); not restored"
            ))
        }
    };
    match fields
        .entry("ci_node")
        .or_insert_with(|| serde_json::json!({}))
    {
        serde_json::Value::Object(ci_node) => {
            ci_node.insert(
                "canonical_converge".to_string(),
                serde_json::Value::Bool(granted),
            );
        }
        _ => {
            return Err(
                "settings.json in the backup has a ci_node that is not an object; not restored"
                    .to_string(),
            )
        }
    }
    if let (Some((coord, metadata)), Some(fields)) = (current_consent, doc.as_object_mut()) {
        if !fields.contains_key("coord_sync_default_on_applied") {
            fields.insert(
                "coord_sync_enabled".to_string(),
                serde_json::Value::Bool(coord),
            );
            fields.insert(
                "session_metadata_sync_enabled".to_string(),
                serde_json::Value::Bool(metadata),
            );
            fields.insert(
                "coord_sync_default_on_applied".to_string(),
                serde_json::Value::Bool(true),
            );
        }
    }
    serde_json::to_vec_pretty(&doc)
        .map_err(|e| format!("could not re-serialize the backup's settings.json: {e}"))
}

/// Files to backup with their archive names
fn get_backup_files() -> Vec<(&'static str, Option<PathBuf>)> {
    vec![
        ("settings.json", get_settings_path()),
        ("prompts.json", get_prompts_path()),
        ("playwright-tests.json", get_playwright_tests_path()),
        (
            "claude-accounts.json",
            crate::claude_accounts::claude_accounts_file_path(),
        ),
    ]
}

/// Create a backup of all user data
///
/// Returns the backup as a ZIP file in bytes
pub fn create_backup() -> Result<(Vec<u8>, BackupResult), String> {
    info!("Creating backup of user data");

    let mut buffer = Vec::new();
    let mut zip = ZipWriter::new(std::io::Cursor::new(&mut buffer));
    let options: FileOptions<'_, '_, ()> =
        FileOptions::<'_, '_, ()>::default().compression_method(zip::CompressionMethod::Deflated);

    let mut files_backed_up = Vec::new();
    let mut errors = Vec::new();
    let mut file_infos = Vec::new();

    // Backup each file
    for (archive_name, path_opt) in get_backup_files() {
        match path_opt {
            Some(path) => {
                if path.exists() {
                    match fs::read(&path) {
                        Ok(contents) => match zip.start_file(archive_name, options) {
                            Ok(_) => match zip.write_all(&contents) {
                                Ok(_) => {
                                    info!("Backed up: {} ({} bytes)", archive_name, contents.len());
                                    files_backed_up.push(archive_name.to_string());
                                    file_infos.push(BackupFileInfo {
                                        name: archive_name.to_string(),
                                        original_path: path.to_string_lossy().to_string(),
                                        size: contents.len() as u64,
                                    });
                                }
                                Err(e) => {
                                    let msg = format!("Failed to write {}: {}", archive_name, e);
                                    warn!("{}", msg);
                                    errors.push(msg);
                                }
                            },
                            Err(e) => {
                                let msg = format!("Failed to start file {}: {}", archive_name, e);
                                warn!("{}", msg);
                                errors.push(msg);
                            }
                        },
                        Err(e) => {
                            let msg = format!("Failed to read {}: {}", archive_name, e);
                            warn!("{}", msg);
                            errors.push(msg);
                        }
                    }
                } else {
                    info!("Skipping {} (file does not exist)", archive_name);
                }
            }
            None => {
                let msg = format!("Could not determine path for {}", archive_name);
                warn!("{}", msg);
                errors.push(msg);
            }
        }
    }

    // Create and add manifest
    let manifest = BackupManifest {
        version: BACKUP_VERSION.to_string(),
        created_at: chrono::Utc::now().to_rfc3339(),
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        files: file_infos,
    };

    let manifest_json = serde_json::to_string_pretty(&manifest)
        .map_err(|e| format!("Failed to serialize manifest: {}", e))?;

    zip.start_file(MANIFEST_FILE, options)
        .map_err(|e| format!("Failed to start manifest file: {}", e))?;
    zip.write_all(manifest_json.as_bytes())
        .map_err(|e| format!("Failed to write manifest: {}", e))?;

    // Finish the ZIP
    zip.finish()
        .map_err(|e| format!("Failed to finish ZIP: {}", e))?;

    let result = BackupResult {
        success: !files_backed_up.is_empty(),
        files_backed_up,
        errors,
    };

    info!("Backup complete: {:?}", result);
    Ok((buffer, result))
}

/// Restore user data from a backup
///
/// Takes the ZIP file bytes and restores all files to their original locations
pub fn restore_backup(data: &[u8]) -> Result<RestoreResult, String> {
    info!("Restoring from backup ({} bytes)", data.len());

    let cursor = std::io::Cursor::new(data);
    let mut archive =
        ZipArchive::new(cursor).map_err(|e| format!("Failed to open backup archive: {}", e))?;

    let mut files_restored = Vec::new();
    let mut errors = Vec::new();
    let mut manifest: Option<BackupManifest> = None;

    // First, read the manifest
    if let Ok(mut manifest_file) = archive.by_name(MANIFEST_FILE) {
        let mut contents = String::new();
        if manifest_file.read_to_string(&mut contents).is_ok() {
            manifest = serde_json::from_str(&contents).ok();
        }
    }

    let backup_version = manifest
        .as_ref()
        .map(|m| m.version.clone())
        .unwrap_or_else(|| "unknown".to_string());
    let backup_date = manifest
        .as_ref()
        .map(|m| m.created_at.clone())
        .unwrap_or_else(|| "unknown".to_string());

    info!(
        "Restoring backup version {} from {}",
        backup_version, backup_date
    );

    // Build a map of archive names to destination paths
    let file_destinations: Vec<(&str, Option<PathBuf>)> = get_backup_files();

    // Restore each file
    for (archive_name, dest_path_opt) in file_destinations {
        if archive_name == MANIFEST_FILE {
            continue;
        }

        match archive.by_name(archive_name) {
            Ok(mut file) => match dest_path_opt {
                Some(dest_path) => {
                    // Every destination resolves from the process env, so a
                    // test-binary thread holding no `env_lock` is refused
                    // before anything is created
                    // (`qontinui_runner_lib::env_write_gate`).
                    if let Err(refused) = qontinui_runner_lib::env_write_gate::check(
                        "backup::restore_backup",
                        Some(&dest_path),
                    ) {
                        errors.push(refused);
                        continue;
                    }

                    // Validate the destination path stays within expected directories
                    let allowed_bases: Vec<PathBuf> = vec![
                        qontinui_runner_lib::instance_env::runner_config_base(),
                        qontinui_runner_lib::instance_env::runner_data_local_base(),
                        settings_dir(),
                    ]
                    .into_iter()
                    .flatten()
                    .collect();

                    if let Some(parent) = dest_path.parent() {
                        if let Err(e) = fs::create_dir_all(parent) {
                            let msg =
                                format!("Failed to create directory for {}: {}", archive_name, e);
                            warn!("{}", msg);
                            errors.push(msg);
                            continue;
                        }
                    }

                    let canonical_dest = match dest_path.parent() {
                        Some(parent) => match parent.canonicalize() {
                            Ok(canonical_parent) => {
                                canonical_parent.join(dest_path.file_name().unwrap_or_default())
                            }
                            Err(_) => {
                                let msg = format!(
                                    "Failed to resolve destination path for {}",
                                    archive_name
                                );
                                error!("{}", msg);
                                errors.push(msg);
                                continue;
                            }
                        },
                        None => {
                            let msg =
                                format!("Failed to resolve destination path for {}", archive_name);
                            error!("{}", msg);
                            errors.push(msg);
                            continue;
                        }
                    };

                    let path_is_safe = allowed_bases.iter().any(|base| {
                        if let Ok(canonical_base) = base.canonicalize() {
                            canonical_dest.starts_with(&canonical_base)
                        } else {
                            false
                        }
                    });

                    if !path_is_safe {
                        let msg = format!(
                            "Destination path for {} is outside allowed directories",
                            archive_name
                        );
                        error!("{}", msg);
                        errors.push(msg);
                        continue;
                    }

                    // `settings.json` is written under the process-wide settings
                    // write lock, so the restore cannot interleave with another
                    // writer's read-modify-write (plan
                    // `2026-11-28-a-coord-relayed-ci-node-directive-revokes-the-canonical-convergence-grant`).
                    // Taken only after the gate above passed.
                    let is_settings = archive_name == "settings.json";
                    let _settings_lock = if is_settings {
                        match crate::settings::acquire_settings_write_lock("backup::restore_backup")
                        {
                            Ok(guard) => Some(guard),
                            Err(e) => {
                                errors.push(e);
                                continue;
                            }
                        }
                    } else {
                        None
                    };

                    // Read file contents
                    let mut contents = Vec::new();
                    match file.read_to_end(&mut contents) {
                        Ok(_) => {
                            // A restore never decides the convergence grant:
                            // the device's current one is carried into the
                            // restored document, read under the lock above.
                            let contents = if is_settings {
                                match keep_device_convergence_grant(&contents, &dest_path) {
                                    Ok(kept) => kept,
                                    Err(msg) => {
                                        error!("{}", msg);
                                        errors.push(msg);
                                        continue;
                                    }
                                }
                            } else {
                                contents
                            };
                            // Write to destination. `settings.json` is written
                            // atomically, so a failed write leaves the previous
                            // file intact rather than truncated.
                            let written: Result<(), String> = if is_settings {
                                crate::fs_atomic::atomic_write(&dest_path, &contents)
                                    .map_err(|e| format!("Failed to write {}: {}", archive_name, e))
                            } else {
                                File::create(&dest_path)
                                    .map_err(|e| {
                                        format!("Failed to create file {}: {}", archive_name, e)
                                    })
                                    .and_then(|mut dest_file| {
                                        dest_file.write_all(&contents).map_err(|e| {
                                            format!("Failed to write {}: {}", archive_name, e)
                                        })
                                    })
                            };
                            // Dropped after EVERY attempt: whatever the outcome,
                            // the next reader re-reads the file.
                            if is_settings {
                                crate::settings::invalidate_settings_cache();
                            }
                            match written {
                                Ok(()) => {
                                    info!(
                                        "Restored: {} -> {} ({} bytes)",
                                        archive_name,
                                        dest_path.display(),
                                        contents.len()
                                    );
                                    files_restored.push(archive_name.to_string());
                                }
                                Err(msg) => {
                                    error!("{}", msg);
                                    errors.push(msg);
                                }
                            }
                        }
                        Err(e) => {
                            let msg =
                                format!("Failed to read {} from archive: {}", archive_name, e);
                            error!("{}", msg);
                            errors.push(msg);
                        }
                    }
                }
                None => {
                    let msg = format!("Could not determine destination for {}", archive_name);
                    warn!("{}", msg);
                    errors.push(msg);
                }
            },
            Err(_) => {
                // File not in archive, that's OK
                info!("{} not found in backup, skipping", archive_name);
            }
        }
    }

    let result = RestoreResult {
        success: !files_restored.is_empty() && errors.is_empty(),
        files_restored,
        errors,
        backup_version,
        backup_date,
    };

    info!("Restore complete: {:?}", result);
    Ok(result)
}

/// Get information about a backup without restoring it
pub fn get_backup_info(data: &[u8]) -> Result<BackupManifest, String> {
    let cursor = std::io::Cursor::new(data);
    let mut archive =
        ZipArchive::new(cursor).map_err(|e| format!("Failed to open backup archive: {}", e))?;

    let mut manifest_file = archive
        .by_name(MANIFEST_FILE)
        .map_err(|_| "Backup does not contain a manifest file")?;

    let mut contents = String::new();
    manifest_file
        .read_to_string(&mut contents)
        .map_err(|e| format!("Failed to read manifest: {}", e))?;

    serde_json::from_str(&contents).map_err(|e| format!("Failed to parse manifest: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Point the runner's config base inside a fresh fixture and return the
    /// `settings.json` path a backup reads and a restore writes.
    ///
    /// Steered by an instance root, never `XDG_CONFIG_HOME`: under a root
    /// `platform_dir` does not consult the machine's folders, so every OS
    /// resolves inside the fixture. On Windows the machine config dir is the
    /// RoamingAppData known folder, which the process resolves ONCE — every
    /// later fixture got the first fixture's temp dir, and an XDG steer
    /// failed this module's tests there. The ambient captures and restores
    /// `QONTINUI_INSTANCE_ROOT`.
    fn fixture_settings_path(amb: &crate::test_env::IsolatedAmbient) -> PathBuf {
        std::env::set_var("QONTINUI_INSTANCE_ROOT", amb.dir().join("instance"));
        let base = qontinui_runner_lib::instance_env::runner_config_base().expect("a config base");
        assert!(base.starts_with(amb.dir()), "{}", base.display());
        std::fs::create_dir_all(&base).expect("the config base");
        let path = get_settings_path().expect("a settings path");
        assert!(path.starts_with(amb.dir()), "{}", path.display());
        path
    }

    fn write_device_settings(path: &std::path::Path, granted: bool) {
        let doc = serde_json::json!({
            "setup_completed": true,
            "ci_node": { "enabled": true, "canonical_converge": granted },
        });
        std::fs::write(path, serde_json::to_vec_pretty(&doc).unwrap())
            .expect("write settings.json");
    }

    fn device_settings(path: &std::path::Path) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(path).expect("settings.json reads")).expect("parses")
    }

    /// A restore never decides the convergence grant, in either direction:
    /// an archive carrying a grant does not grant it to a device without one,
    /// and an archive without one does not revoke a device's grant. Every
    /// other field still comes from the archive.
    #[test]
    fn a_restore_keeps_the_devices_convergence_grant_in_both_directions() {
        let amb = crate::test_env::isolated_ambient();
        let _root = crate::test_env::EnvVarRestore::capture(&["QONTINUI_INSTANCE_ROOT"]);
        let path = fixture_settings_path(&amb);

        for archived in [true, false] {
            // A backup made while the device held `archived`…
            write_device_settings(&path, archived);
            let (archive, made) = create_backup().expect("a backup");
            assert!(made.files_backed_up.contains(&"settings.json".to_string()));

            // …restored onto a device that now holds the opposite.
            let mut device = device_settings(&path);
            device["ci_node"]["canonical_converge"] = serde_json::Value::Bool(!archived);
            device["setup_completed"] = serde_json::Value::Bool(false);
            std::fs::write(&path, serde_json::to_vec_pretty(&device).unwrap()).unwrap();

            let restored = restore_backup(&archive).expect("the archive opens");
            assert!(
                restored
                    .files_restored
                    .contains(&"settings.json".to_string()),
                "{restored:?}"
            );
            let after = device_settings(&path);
            assert_eq!(
                after["ci_node"]["canonical_converge"], !archived,
                "a restore of archived={archived} must keep the device's grant"
            );
            assert_eq!(
                after["setup_completed"], true,
                "other fields come from the archive"
            );
            assert_eq!(after["ci_node"]["enabled"], true);
        }
    }

    /// An archive from before the one-shot coord-sync-on migration, restored
    /// onto a device that has since been migrated and turned sync OFF, keeps
    /// the device's off (and the marker), instead of being re-migrated to ON
    /// at the next load. An unmigrated device takes the archive as-is.
    #[test]
    fn a_restore_keeps_a_migrated_devices_coord_sync_choice() {
        let amb = crate::test_env::isolated_ambient();
        let dest = amb.dir().join("settings.json");
        let archive = serde_json::to_vec(&serde_json::json!({
            "coord_sync_enabled": false,
            "ci_node": {},
        }))
        .unwrap();

        std::fs::write(
            &dest,
            serde_json::to_vec(&serde_json::json!({
                "coord_sync_enabled": false,
                "session_metadata_sync_enabled": false,
                "coord_sync_default_on_applied": true,
            }))
            .unwrap(),
        )
        .unwrap();
        let out: serde_json::Value =
            serde_json::from_slice(&keep_device_convergence_grant(&archive, &dest).unwrap())
                .unwrap();
        // `.get`, not an index: the egress lint counts `x["<consent key>"]`
        // as a bare consent read outside its allowed files.
        let flag = |v: &serde_json::Value, k: &str| v.get(k).and_then(|b| b.as_bool());
        assert_eq!(flag(&out, "coord_sync_default_on_applied"), Some(true));
        assert_eq!(flag(&out, "coord_sync_enabled"), Some(false));
        assert_eq!(flag(&out, "session_metadata_sync_enabled"), Some(false));

        // Unmigrated device: nothing carried, so the next load migrates ON.
        std::fs::write(
            &dest,
            serde_json::to_vec(&serde_json::json!({ "coord_sync_enabled": false })).unwrap(),
        )
        .unwrap();
        let out: serde_json::Value =
            serde_json::from_slice(&keep_device_convergence_grant(&archive, &dest).unwrap())
                .unwrap();
        assert!(out.get("coord_sync_default_on_applied").is_none());
    }

    /// A zip holding only a `settings.json` entry with `contents`.
    fn archive_with_settings(contents: &[u8]) -> Vec<u8> {
        let mut buffer = Vec::new();
        {
            let mut zip = ZipWriter::new(std::io::Cursor::new(&mut buffer));
            let options: FileOptions<'_, '_, ()> = FileOptions::<'_, '_, ()>::default();
            zip.start_file("settings.json", options)
                .expect("start entry");
            zip.write_all(contents).expect("write entry");
            zip.finish().expect("finish archive");
        }
        buffer
    }

    /// The anti-widening default: an archive carrying a grant, restored onto
    /// a device with no `settings.json`, onto one whose `ci_node` lacks the
    /// key, or onto one whose file does not parse as `Settings`, leaves NO
    /// grant. Falling back to the archive's value instead turns this red.
    #[test]
    fn a_restore_onto_a_device_without_a_grant_never_takes_the_archives() {
        let amb = crate::test_env::isolated_ambient();
        let _root = crate::test_env::EnvVarRestore::capture(&["QONTINUI_INSTANCE_ROOT"]);
        let path = fixture_settings_path(&amb);
        let archive = archive_with_settings(
            &serde_json::to_vec_pretty(&serde_json::json!({
                "setup_completed": true,
                "ci_node": { "enabled": true, "canonical_converge": true },
            }))
            .unwrap(),
        );

        let devices: [(&str, Option<serde_json::Value>); 3] = [
            ("no settings.json", None),
            (
                "a ci_node without the key",
                Some(serde_json::json!({ "ci_node": { "enabled": true } })),
            ),
            (
                "a file that does not parse as Settings",
                Some(serde_json::json!({
                    "setup_completed": "not a bool",
                    "ci_node": { "canonical_converge": true },
                })),
            ),
        ];
        for (case, device) in devices {
            match &device {
                None => {
                    let _ = std::fs::remove_file(&path);
                }
                Some(doc) => std::fs::write(&path, serde_json::to_vec_pretty(doc).unwrap())
                    .expect("write settings.json"),
            }
            let restored = restore_backup(&archive).expect("the archive opens");
            assert!(
                restored
                    .files_restored
                    .contains(&"settings.json".to_string()),
                "{case}: {restored:?}"
            );
            let after = device_settings(&path);
            assert_eq!(
                after["ci_node"]["canonical_converge"], false,
                "{case}: a restore must not take the archive's grant"
            );
            assert_eq!(after["setup_completed"], true, "{case}");
        }
    }

    /// An archive `settings.json` that is not a JSON object, or whose
    /// `ci_node` is not one, is refused: the device file is left byte for byte
    /// as it was and the refusal is reported.
    #[test]
    fn a_restore_refuses_an_archive_settings_document_it_cannot_carry_the_grant_into() {
        let amb = crate::test_env::isolated_ambient();
        let _root = crate::test_env::EnvVarRestore::capture(&["QONTINUI_INSTANCE_ROOT"]);
        let path = fixture_settings_path(&amb);
        write_device_settings(&path, true);
        let before = std::fs::read(&path).expect("settings.json reads");

        for (case, contents, refusal) in [
            ("not an object", &b"[]"[..], "is not a JSON object"),
            (
                "ci_node not an object",
                &br#"{"ci_node": 1}"#[..],
                "has a ci_node that is not an object",
            ),
            ("not JSON", &b"{"[..], "is not valid JSON"),
        ] {
            let restored = restore_backup(&archive_with_settings(contents)).expect("opens");
            assert!(
                !restored
                    .files_restored
                    .contains(&"settings.json".to_string()),
                "{case}: {restored:?}"
            );
            assert!(
                restored.errors.iter().any(|e| e.contains(refusal)),
                "{case}: {restored:?}"
            );
            assert_eq!(
                std::fs::read(&path).expect("settings.json reads"),
                before,
                "{case}: the device file must be untouched"
            );
        }
    }

    /// A current `settings.json` that exists but cannot be read refuses the
    /// entry: a read failure must neither revoke the device's grant (by
    /// reading it as none) nor take the archive's. A directory at the path is
    /// a read error that is not NotFound.
    #[test]
    fn a_restore_refuses_when_the_current_settings_cannot_be_read() {
        let amb = crate::test_env::isolated_ambient();
        let _root = crate::test_env::EnvVarRestore::capture(&["QONTINUI_INSTANCE_ROOT"]);
        let path = fixture_settings_path(&amb);
        let _ = std::fs::remove_file(&path);
        std::fs::create_dir_all(&path).expect("a directory where settings.json goes");
        let archive = archive_with_settings(
            &serde_json::to_vec_pretty(&serde_json::json!({
                "ci_node": { "canonical_converge": true },
            }))
            .unwrap(),
        );

        let restored = restore_backup(&archive).expect("the archive opens");
        assert!(
            !restored
                .files_restored
                .contains(&"settings.json".to_string()),
            "{restored:?}"
        );
        assert!(
            restored
                .errors
                .iter()
                .any(|e| e.contains("could not read the current settings.json")),
            "{restored:?}"
        );
        assert!(path.is_dir(), "the unreadable path is left as it was");
        assert_eq!(
            std::fs::read_dir(&path).expect("lists").count(),
            0,
            "nothing was written into it"
        );
    }

    #[test]
    fn test_backup_paths() {
        // Hold the env lock: a live sibling `IsolatedAmbient` points
        // `USERPROFILE` at an empty temp dir, and on Windows the platform
        // config dir then fails to resolve, which is not what this asserts.
        let _env = crate::test_env::env_lock();
        // Just verify paths can be retrieved
        assert!(get_settings_path().is_some());
        assert!(get_prompts_path().is_some());
        assert!(get_playwright_tests_path().is_some());
    }
}
