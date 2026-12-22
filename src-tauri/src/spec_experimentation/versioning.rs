//! Spec versioning — tracks spec changes over time with content hashing and diffs.

use serde::{Deserialize, Serialize};
use tracing::info;

use crate::database::pg::PgDb;

// ── Types ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpecVersion {
    pub id: String,
    pub spec_id: String,
    pub version_number: i64,
    pub content_hash: String,
    pub spec_json: String,
    pub change_summary: Option<String>,
    pub change_type: String,
    pub parent_version_id: Option<String>,
    pub assertion_count: i64,
    pub group_count: i64,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpecDiff {
    pub added_groups: Vec<GroupSummary>,
    pub removed_groups: Vec<GroupSummary>,
    pub modified_groups: Vec<GroupModification>,
    pub added_assertions: Vec<AssertionSummary>,
    pub removed_assertions: Vec<AssertionSummary>,
    pub modified_assertions: Vec<AssertionModification>,
    pub has_changes: bool,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupSummary {
    pub id: String,
    pub name: String,
    pub assertion_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupModification {
    pub id: String,
    pub name: String,
    pub added_assertions: Vec<String>,
    pub removed_assertions: Vec<String>,
    pub modified_assertions: Vec<AssertionModification>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssertionSummary {
    pub id: String,
    pub description: String,
    pub group_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssertionModification {
    pub id: String,
    pub field: String,
    pub from: String,
    pub to: String,
}

// ── Core functions ────────────────────────────────────────────────────

/// Count assertions and groups in a spec JSON.
fn count_spec_stats(spec_json: &str) -> (i64, i64) {
    let parsed: serde_json::Value = match serde_json::from_str(spec_json) {
        Ok(v) => v,
        Err(_) => return (0, 0),
    };

    let groups = parsed
        .get("groups")
        .and_then(|g| g.as_array())
        .map(|g| g.len())
        .unwrap_or(0) as i64;

    let assertions: i64 = parsed
        .get("groups")
        .and_then(|g| g.as_array())
        .map(|groups| {
            groups
                .iter()
                .map(|g| {
                    g.get("assertions")
                        .and_then(|a| a.as_array())
                        .map(|a| a.len())
                        .unwrap_or(0)
                })
                .sum::<usize>() as i64
        })
        .unwrap_or(0);

    (assertions, groups)
}

/// Digest recorded for a spec the canonicalizer refuses (an integer outside
/// ±(2^53 - 1) that `serde_json` holds as an `i64`/`u64`, or NaN/infinity):
/// SHA-256 of the raw `spec_json` bytes, under a
/// distinct prefix so it is never mistaken for an RFC 8785 digest.
fn raw_bytes_digest(spec_json: &str) -> String {
    use sha2::{Digest, Sha256};
    format!(
        "sha256raw-{}",
        hex::encode(Sha256::digest(spec_json.as_bytes()))
    )
}

/// Does `latest` already hold the spec `spec_json` (parsed as `parsed`)?
///
/// The comparison recomputes the canonical hash from `latest.spec_json`
/// rather than trusting `latest.content_hash`: that column holds whatever
/// algorithm wrote the row, so a digest stored by an older canonicalizer
/// would make an unchanged spec look changed and mint a spurious version.
/// It falls back to byte-equality of the `spec_json` text when either side
/// is not valid JSON (both would otherwise parse to `Null` and compare equal)
/// or has no canonical hash (an integer outside ±(2^53 - 1) held as
/// `i64`/`u64`, or NaN/infinity, which RFC 8785 cannot carry exactly, so a
/// hash could merge two distinct specs).
///
/// Not covered: without `serde_json`'s `arbitrary_precision`, an integer
/// literal at or beyond 2^64 parses as an `f64`, which the canonicalizer
/// accepts, so two specs differing only in such a literal compare equal here.
fn latest_holds_spec(latest: &SpecVersion, parsed: &serde_json::Value, spec_json: &str) -> bool {
    let new_is_json = serde_json::from_str::<serde_json::Value>(spec_json).is_ok();
    let latest_parsed = serde_json::from_str::<serde_json::Value>(&latest.spec_json).ok();
    if let (true, Some(latest_parsed)) = (new_is_json, latest_parsed) {
        if let (Ok(new_hash), Ok(latest_hash)) = (
            crate::spec_api::hashing::canonical_hash(parsed),
            crate::spec_api::hashing::canonical_hash(&latest_parsed),
        ) {
            return new_hash == latest_hash;
        }
    }
    latest.spec_json == spec_json
}

/// Snapshot a spec's current state into the version history.
/// Skips if the latest version already holds the same spec (see
/// [`latest_holds_spec`]). Never fails because a spec cannot be hashed.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
pub async fn snapshot_spec_version(
    pg: &PgDb,
    spec_id: &str,
    spec_json: &str,
    change_summary: Option<&str>,
    change_type: &str,
) -> Result<SpecVersion, String> {
    let parsed: serde_json::Value =
        serde_json::from_str(spec_json).unwrap_or(serde_json::Value::Null);
    let content_hash = match crate::spec_api::hashing::canonical_hash(&parsed) {
        Ok(hash) => hash,
        Err(e) => {
            tracing::warn!(
                spec_id = %spec_id,
                error = %e,
                "spec has no canonical hash; recording a raw-bytes digest and deduping by byte equality"
            );
            raw_bytes_digest(spec_json)
        }
    };
    let (assertion_count, group_count) = count_spec_stats(spec_json);

    let latest = get_latest_version(pg, spec_id).await?;
    if let Some(ref latest) = latest {
        if latest_holds_spec(latest, &parsed, spec_json) {
            return Ok(latest.clone());
        }
    }

    let id = format!("sv-{}", uuid::Uuid::new_v4());
    let now = chrono::Utc::now().to_rfc3339();
    let version_number = latest.as_ref().map(|v| v.version_number + 1).unwrap_or(1);
    let parent_version_id = latest.as_ref().map(|v| v.id.clone());

    let version = SpecVersion {
        id: id.clone(),
        spec_id: spec_id.to_string(),
        version_number,
        content_hash: content_hash.clone(),
        spec_json: spec_json.to_string(),
        change_summary: change_summary.map(|s| s.to_string()),
        change_type: change_type.to_string(),
        parent_version_id: parent_version_id.clone(),
        assertion_count,
        group_count,
        created_at: now.clone(),
    };

    pg.insert_spec_version(
        &id,
        spec_id,
        version_number,
        &content_hash,
        spec_json,
        change_summary,
        change_type,
        parent_version_id.as_deref(),
        assertion_count,
        group_count,
        &now,
    )
    .await?;

    info!(
        "Versioned spec '{}' → v{} (hash={}, {} groups, {} assertions)",
        spec_id,
        version_number,
        &content_hash[..8],
        group_count,
        assertion_count
    );

    Ok(version)
}

/// Get the latest version of a spec.
pub async fn get_latest_version(pg: &PgDb, spec_id: &str) -> Result<Option<SpecVersion>, String> {
    let row = pg.get_latest_spec_version(spec_id).await?;
    Ok(row.map(|r| SpecVersion {
        id: r.id,
        spec_id: r.spec_id,
        version_number: r.version_number,
        content_hash: r.content_hash,
        spec_json: r.spec_json,
        change_summary: r.change_summary,
        change_type: r.change_type,
        parent_version_id: r.parent_version_id,
        assertion_count: r.assertion_count,
        group_count: r.group_count,
        created_at: r.created_at,
    }))
}

/// Get version history for a spec.
pub async fn get_version_history(
    pg: &PgDb,
    spec_id: &str,
    limit: Option<i64>,
) -> Result<Vec<SpecVersion>, String> {
    let limit = limit.unwrap_or(50);
    let rows = pg.get_spec_version_history(spec_id, limit).await?;
    Ok(rows
        .into_iter()
        .map(|r| SpecVersion {
            id: r.id,
            spec_id: r.spec_id,
            version_number: r.version_number,
            content_hash: r.content_hash,
            spec_json: r.spec_json,
            change_summary: r.change_summary,
            change_type: r.change_type,
            parent_version_id: r.parent_version_id,
            assertion_count: r.assertion_count,
            group_count: r.group_count,
            created_at: r.created_at,
        })
        .collect())
}

/// Compute a structured diff between two spec JSON strings.
pub fn diff_specs(old_json: &str, new_json: &str) -> Result<SpecDiff, String> {
    let old: serde_json::Value =
        serde_json::from_str(old_json).map_err(|e| format!("Failed to parse old spec: {}", e))?;
    let new: serde_json::Value =
        serde_json::from_str(new_json).map_err(|e| format!("Failed to parse new spec: {}", e))?;

    let old_groups = extract_groups(&old);
    let new_groups = extract_groups(&new);

    let mut added_groups = Vec::new();
    let mut removed_groups = Vec::new();
    let mut modified_groups = Vec::new();
    let mut added_assertions = Vec::new();
    let mut removed_assertions = Vec::new();
    let mut modified_assertions = Vec::new();

    // Find added and modified groups
    for (gid, new_group) in &new_groups {
        if let Some(old_group) = old_groups.get(gid) {
            // Group exists in both — diff assertions
            let old_assertions = extract_assertions(old_group);
            let new_assertions = extract_assertions(new_group);

            let mut g_added = Vec::new();
            let mut g_removed = Vec::new();
            let mut g_modified = Vec::new();

            for (aid, new_a) in &new_assertions {
                if let Some(old_a) = old_assertions.get(aid) {
                    // Assertion exists in both — check for modifications
                    let mods = diff_assertion(old_a, new_a, aid);
                    if !mods.is_empty() {
                        g_modified.extend(mods.clone());
                        modified_assertions.extend(mods);
                    }
                } else {
                    g_added.push(aid.clone());
                    added_assertions.push(AssertionSummary {
                        id: aid.clone(),
                        description: new_a
                            .get("description")
                            .and_then(|d| d.as_str())
                            .unwrap_or("")
                            .to_string(),
                        group_id: gid.clone(),
                    });
                }
            }

            for (aid, old_a) in &old_assertions {
                if !new_assertions.contains_key(aid) {
                    g_removed.push(aid.clone());
                    removed_assertions.push(AssertionSummary {
                        id: aid.clone(),
                        description: old_a
                            .get("description")
                            .and_then(|d| d.as_str())
                            .unwrap_or("")
                            .to_string(),
                        group_id: gid.clone(),
                    });
                }
            }

            if !g_added.is_empty() || !g_removed.is_empty() || !g_modified.is_empty() {
                modified_groups.push(GroupModification {
                    id: gid.clone(),
                    name: new_group
                        .get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or("")
                        .to_string(),
                    added_assertions: g_added,
                    removed_assertions: g_removed,
                    modified_assertions: g_modified,
                });
            }
        } else {
            // New group
            let assertions = extract_assertions(new_group);
            added_groups.push(GroupSummary {
                id: gid.clone(),
                name: new_group
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
                    .to_string(),
                assertion_count: assertions.len(),
            });
            for (aid, a) in &assertions {
                added_assertions.push(AssertionSummary {
                    id: aid.clone(),
                    description: a
                        .get("description")
                        .and_then(|d| d.as_str())
                        .unwrap_or("")
                        .to_string(),
                    group_id: gid.clone(),
                });
            }
        }
    }

    // Find removed groups
    for (gid, old_group) in &old_groups {
        if !new_groups.contains_key(gid) {
            let assertions = extract_assertions(old_group);
            removed_groups.push(GroupSummary {
                id: gid.clone(),
                name: old_group
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
                    .to_string(),
                assertion_count: assertions.len(),
            });
            for (aid, a) in &assertions {
                removed_assertions.push(AssertionSummary {
                    id: aid.clone(),
                    description: a
                        .get("description")
                        .and_then(|d| d.as_str())
                        .unwrap_or("")
                        .to_string(),
                    group_id: gid.clone(),
                });
            }
        }
    }

    let has_changes = !added_groups.is_empty()
        || !removed_groups.is_empty()
        || !modified_groups.is_empty()
        || !added_assertions.is_empty()
        || !removed_assertions.is_empty()
        || !modified_assertions.is_empty();

    let mut summary_parts = Vec::new();
    if !added_groups.is_empty() {
        summary_parts.push(format!("Added {} group(s)", added_groups.len()));
    }
    if !removed_groups.is_empty() {
        summary_parts.push(format!("Removed {} group(s)", removed_groups.len()));
    }
    if !modified_groups.is_empty() {
        summary_parts.push(format!("Modified {} group(s)", modified_groups.len()));
    }
    if !added_assertions.is_empty() {
        summary_parts.push(format!("{} assertion(s) added", added_assertions.len()));
    }
    if !removed_assertions.is_empty() {
        summary_parts.push(format!("{} assertion(s) removed", removed_assertions.len()));
    }
    let summary = if summary_parts.is_empty() {
        "No changes".to_string()
    } else {
        summary_parts.join(", ")
    };

    Ok(SpecDiff {
        added_groups,
        removed_groups,
        modified_groups,
        added_assertions,
        removed_assertions,
        modified_assertions,
        has_changes,
        summary,
    })
}

/// Diff two spec versions by their version numbers.
pub async fn diff_spec_versions(
    pg: &PgDb,
    spec_id: &str,
    from_version: i64,
    to_version: i64,
) -> Result<SpecDiff, String> {
    let (old_json, new_json) = pg
        .get_spec_json_for_versions(spec_id, from_version, to_version)
        .await?;
    diff_specs(&old_json, &new_json)
}

// ── Helpers ───────────────────────────────────────────────────────────

fn extract_groups(
    spec: &serde_json::Value,
) -> std::collections::HashMap<String, &serde_json::Value> {
    let mut map = std::collections::HashMap::new();
    if let Some(groups) = spec.get("groups").and_then(|g| g.as_array()) {
        for group in groups {
            if let Some(id) = group.get("id").and_then(|i| i.as_str()) {
                map.insert(id.to_string(), group);
            }
        }
    }
    map
}

fn extract_assertions(
    group: &serde_json::Value,
) -> std::collections::HashMap<String, &serde_json::Value> {
    let mut map = std::collections::HashMap::new();
    if let Some(assertions) = group.get("assertions").and_then(|a| a.as_array()) {
        for assertion in assertions {
            if let Some(id) = assertion.get("id").and_then(|i| i.as_str()) {
                map.insert(id.to_string(), assertion);
            }
        }
    }
    map
}

/// Key-order-independent rendering, so a version diff never reports a
/// "modified" field whose only change is key order (`serde_json`'s
/// `preserve_order` is on for this build; see `util::json_canon`).
fn canonical_string(v: &serde_json::Value) -> String {
    crate::util::json_canon::to_canonical_string(v).unwrap_or_else(|_| v.to_string())
}

fn diff_assertion(
    old: &serde_json::Value,
    new: &serde_json::Value,
    assertion_id: &str,
) -> Vec<AssertionModification> {
    let mut mods = Vec::new();
    let fields = ["description", "assertionType", "severity", "enabled"];

    for field in &fields {
        let old_val = old.get(field).map(canonical_string).unwrap_or_default();
        let new_val = new.get(field).map(canonical_string).unwrap_or_default();
        if old_val != new_val {
            mods.push(AssertionModification {
                id: assertion_id.to_string(),
                field: field.to_string(),
                from: old_val,
                to: new_val,
            });
        }
    }

    // Check target criteria changes
    let old_criteria = old
        .get("target")
        .and_then(|t| t.get("criteria"))
        .map(canonical_string)
        .unwrap_or_default();
    let new_criteria = new
        .get("target")
        .and_then(|t| t.get("criteria"))
        .map(canonical_string)
        .unwrap_or_default();
    if old_criteria != new_criteria {
        mods.push(AssertionModification {
            id: assertion_id.to_string(),
            field: "target.criteria".to_string(),
            from: old_criteria,
            to: new_criteria,
        });
    }

    mods
}

#[cfg(test)]
mod key_order_tests {
    use super::*;

    /// A criteria object whose keys are only REORDERED is not a modification.
    #[test]
    fn diff_assertion_ignores_key_order() {
        let old: serde_json::Value = serde_json::from_str(
            r#"{"description":"d","target":{"criteria":{"role":"button","text":"OK"}}}"#,
        )
        .unwrap();
        let new: serde_json::Value = serde_json::from_str(
            r#"{"target":{"criteria":{"text":"OK","role":"button"}},"description":"d"}"#,
        )
        .unwrap();
        assert!(diff_assertion(&old, &new, "a1").is_empty());
    }
}

#[cfg(test)]
mod latest_comparison_tests {
    use super::*;

    fn version_with(content_hash: &str, spec_json: &str) -> SpecVersion {
        SpecVersion {
            id: "sv-test".to_string(),
            spec_id: "spec".to_string(),
            version_number: 1,
            content_hash: content_hash.to_string(),
            spec_json: spec_json.to_string(),
            change_summary: None,
            change_type: "manual".to_string(),
            parent_version_id: None,
            assertion_count: 0,
            group_count: 0,
            created_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    // Two keys whose UTF-8 and UTF-16 orders disagree: U+FF5E (UTF-8 EF BD 9E,
    // UTF-16 FF5E) and U+1F600 (UTF-8 F0 9F 98 80, UTF-16 D83D DE00). The
    // retired UTF-8-sorting canonicalizer sorted by UTF-8 bytes; RFC 8785 sorts by UTF-16.
    const DIVERGING: &str = "{\"\u{ff5e}\":1,\"\u{1f600}\":2}";
    // sha256 of the retired UTF-8-sorting canonicalizer text {"U+FF5E":1,"U+1F600":2}.
    const OLD_UTF8_SORTED_DIGEST: &str =
        "sha256-5b193f2083e51ba1638f64eec3345f3112c630633cdd63740c16c9565d2069d9";
    // sha256 of the RFC 8785 text {"U+1F600":2,"U+FF5E":1}.
    const RFC8785_DIGEST: &str =
        "sha256-c44a324298283d910e4120a2ff3c2d7746b4a5c9f2d9625c67f6abb58748cf31";

    #[test]
    fn unchanged_spec_with_old_utf8_sorted_stored_hash_is_not_a_new_version() {
        let parsed: serde_json::Value = serde_json::from_str(DIVERGING).unwrap();
        // The new digest really is the RFC 8785 one and differs from the
        // stored one: a stored-hash comparison would call this spec changed.
        let new_hash = crate::spec_api::hashing::canonical_hash(&parsed).unwrap();
        assert_eq!(new_hash, RFC8785_DIGEST);
        assert_ne!(new_hash, OLD_UTF8_SORTED_DIGEST);

        let latest = version_with(OLD_UTF8_SORTED_DIGEST, DIVERGING);
        assert!(latest_holds_spec(&latest, &parsed, DIVERGING));
    }

    #[test]
    fn changed_spec_is_a_new_version() {
        let parsed: serde_json::Value = serde_json::from_str(r#"{"a":2}"#).unwrap();
        let latest = version_with(OLD_UTF8_SORTED_DIGEST, r#"{"a":1}"#);
        assert!(!latest_holds_spec(&latest, &parsed, r#"{"a":2}"#));
    }

    #[test]
    fn key_order_only_change_is_not_a_new_version() {
        let parsed: serde_json::Value = serde_json::from_str(r#"{"b":1,"a":2}"#).unwrap();
        let latest = version_with("sha256-whatever", r#"{"a":2,"b":1}"#);
        assert!(latest_holds_spec(&latest, &parsed, r#"{"b":1,"a":2}"#));
    }

    #[test]
    fn unsafe_integer_spec_resnapshotted_unchanged_adds_no_version() {
        let spec = r#"{"limit":9007199254740993}"#; // 2^53 + 1
        let parsed: serde_json::Value = serde_json::from_str(spec).unwrap();
        assert!(crate::spec_api::hashing::canonical_hash(&parsed).is_err());
        let latest = version_with(&raw_bytes_digest(spec), spec);
        assert!(latest_holds_spec(&latest, &parsed, spec));
    }

    #[test]
    fn unsafe_integer_specs_differing_only_past_double_precision_are_distinct() {
        // 2^53+1 and 2^53+2 round to the same double, so a hash over the
        // rounded value would merge them; byte equality keeps both.
        let a = r#"{"limit":9007199254740993}"#;
        let b = r#"{"limit":9007199254740994}"#;
        let parsed_b: serde_json::Value = serde_json::from_str(b).unwrap();
        let latest = version_with(&raw_bytes_digest(a), a);
        assert!(!latest_holds_spec(&latest, &parsed_b, b));
    }

    #[test]
    fn two_different_malformed_specs_are_distinct() {
        // Both texts would parse to Null; byte equality must decide.
        let a = "{not json";
        let b = "{also not json";
        let latest = version_with("sha256-whatever", a);
        assert!(!latest_holds_spec(&latest, &serde_json::Value::Null, b));
        assert!(latest_holds_spec(&latest, &serde_json::Value::Null, a));
    }

    #[test]
    fn raw_bytes_digest_has_a_distinct_prefix() {
        assert!(raw_bytes_digest("{}").starts_with("sha256raw-"));
    }
}
