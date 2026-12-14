//! Regression gate: **every compose `ports` entry under `crates/` publishes on
//! `127.0.0.1`.**
//!
//! Plan `2026-12-07-dev-tool-docker-publishes-bind-loopback-in-config-runner-and-coord`,
//! Phase 3.
//!
//! The backend generator's runtime harness
//! (`crates/qontinui-backend-generator/run/docker-compose.yml`) publishes its
//! database and its app. A publish with no host IP binds every interface, so
//! this test requires each `ports` entry of each compose file under `crates/`
//! to name `127.0.0.1`: as the first field of the short form
//! (`IP:HOST:CONTAINER`), or as `host_ip` in the long form.
//!
//! # Why it lives in `src-tauri`
//!
//! The generator's Docker-backed tests are `#[ignore]`, and CI does not build the
//! generator crate: the Rust test job names its packages, and the generator is
//! not one of them. The required `test` check runs `src-tauri`'s integration
//! tests, so a test here is one that actually runs.
//!
//! # Not vacuous
//!
//! It asserts that the generator's `run/docker-compose.yml` is among the
//! compose files found and that at least two `ports` entries were read, so
//! moving or renaming that file fails it rather than leaving it green over
//! nothing.

use std::path::{Path, PathBuf};

/// The only host IP a compose publish under `crates/` may bind.
const LOOPBACK: &str = "127.0.0.1";

/// Repo root: `CARGO_MANIFEST_DIR` is `src-tauri/`, so its parent is the
/// checkout root that holds `crates/`.
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("src-tauri always has a parent")
        .to_path_buf()
}

/// `s[r]` without the panicking index, which `clippy::string_slice` denies.
/// Every offset this file slices at is the start of the entry or sits next
/// to an ASCII `:`, so it is always a char boundary; a miss is a bug in this
/// test and panics with that said.
fn sub<R: std::slice::SliceIndex<str, Output = str>>(s: &str, r: R) -> &str {
    s.get(r)
        .expect("an offset beside an ASCII `:` is a char boundary")
}

/// Parse a compose file with its `<<` merge keys applied, as Compose applies
/// them: serde_yaml keeps `<<` as a literal key otherwise, and a `ports` list
/// a merge brings in would never be read.
fn parse_compose(text: &str, label: &str) -> serde_yaml::Value {
    let mut compose: serde_yaml::Value =
        serde_yaml::from_str(text).unwrap_or_else(|e| panic!("parse {label}: {e}"));
    compose
        .apply_merge()
        .unwrap_or_else(|e| panic!("apply merge keys in {label}: {e}"));
    compose
}

/// A compose file name: `docker-compose*.yml`, `docker-compose*.yaml`,
/// `compose*.yml` or `compose*.yaml`.
fn is_compose_file_name(name: &str) -> bool {
    (name.starts_with("docker-compose") || name.starts_with("compose"))
        && (name.ends_with(".yml") || name.ends_with(".yaml"))
}

/// Every compose file under `dir`, skipping build output (`target`),
/// installed packages (`node_modules`) and hidden directories.
fn compose_files_under(dir: &Path, found: &mut Vec<PathBuf>) {
    let entries =
        std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read dir {}: {e}", dir.display()));
    for entry in entries {
        let entry = entry.unwrap_or_else(|e| panic!("read dir {}: {e}", dir.display()));
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let file_type = entry
            .file_type()
            .unwrap_or_else(|e| panic!("file type of {}: {e}", path.display()));
        if file_type.is_dir() {
            if name == "target" || name == "node_modules" || name.starts_with('.') {
                continue;
            }
            compose_files_under(&path, found);
        } else if is_compose_file_name(&name) {
            found.push(path);
        }
    }
}

/// Split a short-form `ports` entry on the `:` separators that are not
/// inside a `${...}` interpolation or a `[...]` IPv6 literal, so
/// `127.0.0.1:${APP_HOST_PORT:-8010}:8000` splits into three fields, not
/// four.
fn split_port_fields(entry: &str) -> Vec<&str> {
    let mut fields = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    let mut prev = '\0';
    for (i, c) in entry.char_indices() {
        match c {
            '{' if prev == '$' => depth += 1,
            '[' => depth += 1,
            '}' | ']' => depth = depth.saturating_sub(1),
            ':' if depth == 0 => {
                fields.push(sub(entry, start..i));
                start = i + 1;
            }
            _ => {}
        }
        prev = c;
    }
    fields.push(sub(entry, start..));
    fields
}

/// The host IP a `ports` entry publishes on, or `None` when it names none
/// (which binds every interface). Like Docker's port parser, the short form
/// takes every field before the last two as the host IP, so an unbracketed
/// IPv6 address (`::1:8000:8000`) is read whole.
fn published_host_ip(entry: &serde_yaml::Value) -> Option<String> {
    match entry {
        serde_yaml::Value::String(short) => match split_port_fields(short).as_slice() {
            [ip @ .., _host, _container] if !ip.is_empty() => Some(ip.join(":")),
            _ => None,
        },
        serde_yaml::Value::Mapping(_) => entry
            .get("host_ip")
            .and_then(|ip| ip.as_str())
            .map(str::to_string),
        _ => None,
    }
}

/// Count the `ports` entries of one compose document and describe each one
/// that does not publish on [`LOOPBACK`].
fn scan_compose(compose: &serde_yaml::Value, label: &str) -> (usize, Vec<String>) {
    let mut entries_read = 0usize;
    let mut violations = Vec::new();
    let Some(services) = compose.get("services").and_then(|s| s.as_mapping()) else {
        return (entries_read, violations);
    };
    for (service_name, service) in services {
        let service_name = service_name.as_str().unwrap_or("<non-string service name>");
        let Some(ports) = service.get("ports").and_then(|p| p.as_sequence()) else {
            continue;
        };
        for entry in ports {
            entries_read += 1;
            let host_ip = published_host_ip(entry);
            if host_ip.as_deref() != Some(LOOPBACK) {
                let host_ip = host_ip.unwrap_or_else(|| "<none: every interface>".to_string());
                violations.push(format!(
                    "{label} service `{service_name}`: ports entry {entry:?} binds host IP {host_ip}"
                ));
            }
        }
    }
    (entries_read, violations)
}

#[test]
fn every_compose_publish_under_crates_binds_loopback() {
    let crates_dir = repo_root().join("crates");
    let mut files = Vec::new();
    compose_files_under(&crates_dir, &mut files);
    files.sort();
    let generator_compose = crates_dir
        .join("qontinui-backend-generator")
        .join("run")
        .join("docker-compose.yml");
    assert!(
        files.contains(&generator_compose),
        "{} is not among the compose files found under {} ({files:?}): it moved or was \
         renamed, so this test would no longer gate it",
        generator_compose.display(),
        crates_dir.display()
    );

    let mut entries_read = 0usize;
    let mut violations = Vec::new();
    for file in &files {
        let label = file.display().to_string();
        let text = std::fs::read_to_string(file).unwrap_or_else(|e| panic!("read {label}: {e}"));
        let (read, found) = scan_compose(&parse_compose(&text, &label), &label);
        entries_read += read;
        violations.extend(found);
    }

    assert!(
        entries_read >= 2,
        "read only {entries_read} compose ports entries from {files:?}; the generator's \
         compose publishes two (database and app), so this test would pass over too little"
    );
    assert!(
        violations.is_empty(),
        "every compose ports entry under crates/ must publish on {LOOPBACK}:\n{}",
        violations.join("\n")
    );
}

#[test]
fn short_form_fields_split_outside_interpolations() {
    assert_eq!(
        split_port_fields("127.0.0.1:${APP_HOST_PORT:-8010}:8000"),
        vec!["127.0.0.1", "${APP_HOST_PORT:-8010}", "8000"]
    );
    assert_eq!(
        split_port_fields("${DB_HOST_PORT:-55432}:5432"),
        vec!["${DB_HOST_PORT:-55432}", "5432"]
    );
    assert_eq!(split_port_fields("8000"), vec!["8000"]);
    assert_eq!(
        split_port_fields("[::1]:8000:8000"),
        vec!["[::1]", "8000", "8000"]
    );
}

#[test]
fn host_ip_is_read_from_both_forms_and_absent_when_unnamed() {
    let ip = |yaml: &str| published_host_ip(&serde_yaml::from_str(yaml).expect("yaml"));
    assert_eq!(
        ip("'127.0.0.1:${APP_HOST_PORT:-8010}:8000'").as_deref(),
        Some(LOOPBACK)
    );
    assert_eq!(ip("'${APP_HOST_PORT:-8010}:8000'"), None);
    assert_eq!(ip("'8000'"), None);
    assert_eq!(ip("8000"), None);
    assert_eq!(
        ip("{target: 8000, published: 8010, host_ip: 127.0.0.1}").as_deref(),
        Some(LOOPBACK)
    );
    assert_eq!(ip("{target: 8000, published: 8010}"), None);
    assert_eq!(ip("'::1:8000:8000'").as_deref(), Some("::1"));
    assert_eq!(ip("'127.0.0.1:53:53/udp'").as_deref(), Some(LOOPBACK));
}

#[test]
fn a_ports_list_brought_in_by_a_merge_key_is_read() {
    let compose = parse_compose(
        concat!(
            "x-publish: &publish\n",
            "  ports: ['8000:8000']\n",
            "services:\n",
            "  app:\n",
            "    <<: *publish\n",
            "    image: app\n",
        ),
        "merge fixture",
    );
    let (read, violations) = scan_compose(&compose, "merge fixture");
    assert_eq!(read, 1, "the merged-in ports entry was not read");
    assert_eq!(violations.len(), 1, "{violations:?}");
}
