//! Regression gate: **every release upload names the release's tag, and a
//! cancelled release run stops.**
//!
//! Plan `2026-12-08-runner-updater-signing-key-is-readable-by-every-push-holder`
//! (qontinui-dev-notes), Phase 1b. `softprops/action-gh-release@v1` takes its
//! tag from the `tag_name` input, else from a `refs/tags/` ref. A release
//! dispatched from `main` has no such ref, so an upload step without
//! `tag_name` never reaches the release `create-release` made, and
//! `publish-update-json` then fails for lack of the Windows installer.

mod common;

use common::repo_root;
use serde_yaml::Value;

const UPLOAD_ACTION: &str = "softprops/action-gh-release@";
const TAG: &str = "v${{ needs.create-release.outputs.release_version }}";
const RUN_AFTER_CREATE: &str = "${{ !cancelled() && needs.create-release.result == 'success' }}";

fn release_yml() -> String {
    let path = repo_root().join(".github/workflows/release.yml");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn parse(text: &str) -> Value {
    serde_yaml::from_str(text).unwrap_or_else(|e| panic!("parse release.yml: {e}"))
}

/// Every `action-gh-release` step of `text`: its name, and its `tag_name`.
fn uploads(text: &str) -> Vec<(String, Option<String>)> {
    let doc = parse(text);
    let jobs = doc["jobs"].as_mapping().expect("release.yml has jobs");
    jobs.values()
        .filter_map(|job| job.get("steps")?.as_sequence())
        .flatten()
        .filter(|step| {
            step.get("uses")
                .and_then(Value::as_str)
                .is_some_and(|uses| uses.starts_with(UPLOAD_ACTION))
        })
        .map(|step| {
            let name = step["name"].as_str().unwrap_or("<unnamed>").to_string();
            let tag = step
                .get("with")
                .and_then(|with| with.get("tag_name"))
                .and_then(Value::as_str)
                .map(str::to_string);
            (name, tag)
        })
        .collect()
}

/// The names of the upload steps whose `tag_name` is absent or is not [`TAG`].
fn untagged(text: &str) -> Vec<String> {
    uploads(text)
        .into_iter()
        .filter(|(_, tag)| tag.as_deref() != Some(TAG))
        .map(|(name, _)| name)
        .collect()
}

#[test]
fn every_release_upload_names_the_tag() {
    let text = release_yml();
    let found = uploads(&text);
    assert_eq!(
        found.len(),
        3,
        "expected the Linux, macOS and Windows upload steps, found {found:?}"
    );
    let bad = untagged(&text);
    assert!(
        bad.is_empty(),
        "these release.yml steps do not pass `tag_name: {TAG}`, so a release \
         dispatched from main uploads their files to no tag: {bad:?}"
    );
}

/// [`TAG`] is only right while `create-release` makes its release under
/// `v<release_version>`: both come from one `get_version` step, which writes
/// the tag as `v` plus the version.
#[test]
fn create_release_makes_the_tag_the_uploads_name() {
    let doc = parse(&release_yml());
    let job = &doc["jobs"]["create-release"];
    assert_eq!(
        job["outputs"]["release_version"].as_str(),
        Some("${{ steps.get_version.outputs.version }}")
    );
    let step = |id: &str| {
        job["steps"]
            .as_sequence()
            .and_then(|steps| steps.iter().find(|s| s["id"].as_str() == Some(id)))
            .unwrap_or_else(|| panic!("create-release has no step with id `{id}`"))
    };
    assert_eq!(
        step("create-release")["with"]["tag_name"].as_str(),
        Some("${{ steps.get_version.outputs.tag }}")
    );
    let script = step("get_version")["run"].as_str().expect("a run script");
    for output in ["version=${version}", "tag=v${version}"] {
        assert!(
            script.contains(&format!("echo \"{output}\" >> \"$GITHUB_OUTPUT\"")),
            "get_version no longer writes `{output}`"
        );
    }
}

/// Mutation check: dropping or changing any ONE step's `tag_name` is caught.
#[test]
fn a_missing_or_wrong_tag_is_caught() {
    let text = release_yml();
    let line = format!("          tag_name: {TAG}\n");
    let sites: Vec<usize> = text.match_indices(&line).map(|(at, _)| at).collect();
    assert_eq!(sites.len(), 3, "one tag line per upload step");
    for at in sites {
        for replacement in ["", "          tag_name: ${{ github.ref_name }}\n"] {
            let mut mutated = text.clone();
            mutated.replace_range(at..at + line.len(), replacement);
            assert_eq!(
                untagged(&mutated).len(),
                1,
                "replacing the tag line at byte {at} with {replacement:?} went unseen"
            );
        }
    }
}

/// `always()` would keep both jobs running through a cancel, so a release of
/// the wrong commit could still publish. The explicit `create-release` check is
/// what lets them run past a skipped or failed need.
#[test]
fn a_cancelled_release_run_stops() {
    let doc = parse(&release_yml());
    for job in ["build", "publish-update-json"] {
        assert_eq!(
            doc["jobs"][job]["if"].as_str(),
            Some(RUN_AFTER_CREATE),
            "release.yml#{job} condition"
        );
    }
}
