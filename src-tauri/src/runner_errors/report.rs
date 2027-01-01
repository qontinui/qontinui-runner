//! What a report says: typed facts, counts and places in the runner's public
//! source, and never a word of the error.

use chrono::{DateTime, Utc};
use qontinui_types::runner_error_triage as contract;
use qontinui_types::runner_error_triage::{Posted, Previous, Report, RUNNER_REPO};
use serde::Serialize;
use serde_json::{json, Value};

use super::fixes::{self, Mark};
use super::kind::Os;
use super::ledger::{Entry, Ledger, Source, Tally};
use super::standing::Why;

/// The body of the request, or what the contract says against it.
pub fn finding(
    list: &Ledger,
    entry: &Entry,
    tally: &Tally,
    why: &Why,
    marks: &[Mark],
) -> Result<Value, String> {
    let report = typed(list, entry, tally, marks)?;
    let title = title(entry, tally);
    let body = body(&report, tally, why);
    let mut keys = vec![contract::resource_key(&entry.sig)];
    keys.extend(report.file.clone());
    let refs = json!({ contract::REPORT_FIELD: report });
    // coord would refuse it with the same words.
    contract::check(&Posted {
        kind: contract::REPORT_KIND,
        topic: contract::REPORT_TOPIC,
        title: &title,
        body: &body,
        resource_keys: &keys,
        artifact_refs: &refs,
        supersedes: None,
    })?;
    Ok(json!({
        "kind": contract::REPORT_KIND,
        "topic": contract::REPORT_TOPIC,
        "repo": RUNNER_REPO,
        "title": title,
        "body": body,
        "resource_keys": keys,
        "artifact_refs": refs,
    }))
}

fn typed(list: &Ledger, entry: &Entry, tally: &Tally, marks: &[Mark]) -> Result<Report, String> {
    let on_coords_clock = |at: DateTime<Utc>| match &list.coord {
        Some(known) => known.on_coords_clock(at),
        None => at,
    };
    let file = Some(entry.file.clone()).filter(|file| !file.is_empty());
    let mut facts: contract::Facts = same_words(&entry.facts)?;
    facts.failures.truncate(contract::FAILURES_MAX);
    Ok(Report {
        schema: contract::ReportSchema::V1,
        sig: entry.sig.clone(),
        source: same_words(&tally.source)?,
        class: same_words(&entry.class)?,
        target: entry.target.clone(),
        line: tally.line.filter(|_| file.is_some()),
        maybe_same: maybe_same(entry, marks),
        file,
        frames: tally.frames.clone(),
        facts,
        more: entry.more,
        count: tally.count,
        days: u32::try_from(tally.days.len()).unwrap_or(u32::MAX),
        first_seen: on_coords_clock(tally.first_seen),
        last_seen: on_coords_clock(tally.last_seen),
        git_sha: tally.build.commit.clone(),
        build_id: tally.build.id.clone(),
        os: same_words(&Os::HERE)?,
        same_minute: list.same_minute(&entry.sig),
        previous: entry.answer.as_ref().map(|answer| Previous {
            finding_id: answer.finding_id,
            at: answer.at,
            outcome: answer.outcome,
        }),
    })
}

/// The list and the contract spell their words the same way.
fn same_words<T: serde::de::DeserializeOwned>(ours: &impl Serialize) -> Result<T, String> {
    let ours = serde_json::to_value(ours).map_err(|e| e.to_string())?;
    serde_json::from_value(ours).map_err(|e| e.to_string())
}

/// This build's fixes in the same file: the error may be an old one in new
/// words. One that has a fix of its own is no other's.
fn maybe_same(entry: &Entry, marks: &[Mark]) -> Vec<String> {
    let mut sigs: Vec<_> = fixes::for_file(marks, &entry.file)
        .map(str::to_owned)
        .collect();
    if sigs.contains(&entry.sig) {
        return Vec::new();
    }
    sigs.sort();
    sigs.dedup();
    sigs.truncate(contract::RELATED_MAX);
    sigs
}

fn title(entry: &Entry, tally: &Tally) -> String {
    let sig = &entry.sig;
    if tally.source == Source::Window {
        let what = entry.facts.exception.as_deref().unwrap_or("error");
        let further = if entry.more {
            "further errors, last "
        } else {
            ""
        };
        let place = match tally.frames.first() {
            Some(frame) => format!("at {frame}"),
            None => "at an unknown place".to_owned(),
        };
        return format!("Runner error in the window: {further}{what} {place} ({sig})");
    }
    if entry.file.is_empty() {
        let what = match &entry.facts.exception_code {
            Some(code) => format!("ended with {code}"),
            None => "ran out of memory".to_owned(),
        };
        return format!("The runner {what} ({sig})");
    }
    let line = tally.line.map_or(String::new(), |line| format!(":{line}"));
    let further = if entry.more { "further errors, " } else { "" };
    format!(
        "Runner error in {}: {further}{}{line} ({sig})",
        entry.target, entry.file
    )
}

fn body(report: &Report, tally: &Tally, why: &Why) -> String {
    let Report {
        sig,
        count,
        days,
        git_sha,
        build_id,
        ..
    } = report;
    let minute = |at: DateTime<Utc>| at.format("%Y-%m-%d %H:%M UTC");
    let times = if *count == 1 { "time" } else { "times" };
    let on_days = if *days == 1 { "day" } else { "days" };
    let mut lines = vec![
        format!("Runner error {sig}."),
        String::new(),
        format!(
            "Seen {count} {times} on {days} {on_days}, from {} to {}. Last by runner {}, build \
             {build_id}, commit {git_sha}.",
            minute(report.first_seen),
            minute(report.last_seen),
            tally.build.version,
        ),
    ];
    let facts = json!(report.facts);
    let facts: Vec<String> = facts
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, value)| format!("{name} {}", plain(value)))
        .collect();
    if !facts.is_empty() {
        lines.push(format!("Facts: {}.", facts.join("; ")));
    }
    if report.more {
        let (whole, part) = match report.source {
            contract::Source::Window => ("the window", "place"),
            _ => ("this file", "call"),
        };
        lines.push(format!(
            "It stands for all further errors of {whole}: one {part} has logged more than five \
             different ones."
        ));
    }
    match why {
        Why::New | Why::Asked => {}
        Why::FixFailed(fix) => lines.push(format!(
            "The fix did not work: {fix} is in this build, and the error goes on."
        )),
        Why::Again => lines.push("It goes on after the last answer.".into()),
    }
    if let Some(previous) = &report.previous {
        lines.push(format!("The last answer: finding {}.", previous.finding_id));
    }
    lines.push(String::new());
    let place = match (report.source, report.frames.is_empty()) {
        (contract::Source::Window, true) => "The error said nothing about its place.",
        (contract::Source::Window, false) => {
            "Its places are in the built files of that commit's window."
        }
        _ => "It is in the source at that commit.",
    };
    lines.push(format!(
        "The message is not in here. {place} It is also on the computer \
         itself at GET http://127.0.0.1:9876/runner-errors/{sig}. How to work on it: \
         agent_playbook/runner-error-triage."
    ));
    lines.join("\n")
}

fn plain(value: &Value) -> String {
    match value {
        Value::Array(items) => items.iter().map(plain).collect::<Vec<_>>().join(", "),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
#[path = "report_tests.rs"]
mod tests;
