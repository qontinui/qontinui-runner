//! What `git status` says about a checkout.

use super::git::Git;
use crate::session::served_residue::stderr_gist;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Status {
    /// The commit it is at. `None`: there is none yet.
    pub head: Option<String>,
    /// Files git keeps track of that were changed, added or deleted.
    pub changed: Vec<String>,
    /// Other files, but not the ignored ones.
    pub untracked: Vec<String>,
    /// Why the lists may lack something.
    pub incomplete: Option<String>,
}

/// The state of `files`, or of the whole checkout when there are none.
pub(super) fn of(git: &Git, files: &[String]) -> Result<Status, String> {
    let mut args = vec![
        "status",
        "--porcelain=v2",
        "--branch",
        "--no-ahead-behind",
        "--no-renames",
        "--ignore-submodules=none",
        "--untracked-files=all",
        "-z",
        "--",
    ];
    args.extend(files.iter().map(String::as_str));
    let printed = git.ask(&args)?;
    let mut status = parse(&printed.out)?;
    if printed.cut {
        status.incomplete = Some("git status listed more files than can be kept".into());
    } else if !printed.err.is_empty() {
        let said = stderr_gist(&printed.err);
        let warning = said.strip_prefix("warning: ").unwrap_or(&said);
        status.incomplete = Some(format!("git status warned: {warning}"));
    }
    Ok(status)
}

fn parse(printed: &[u8]) -> Result<Status, String> {
    let mut status = Status::default();
    let mut head = None;
    let mut records: Vec<&[u8]> = printed.split(|byte| *byte == 0).collect();
    // Every record ends in a zero byte. What follows the last one was cut off.
    records.pop();
    for record in records {
        let record = String::from_utf8_lossy(record);
        if let Some(header) = record.strip_prefix("# ") {
            head = head.or(header.strip_prefix("branch.oid ").map(str::to_string));
        } else if let Some(path) = record.strip_prefix("? ") {
            status.untracked.push(path.to_string());
        } else {
            // The path is the last field and may have spaces in it.
            let fields_before = match record.chars().next() {
                Some('1') => 8,
                // A conflict.
                Some('u') => 10,
                _ => return Err(format!("git status printed an unknown record: {record}")),
            };
            let path = record.splitn(fields_before + 1, ' ').nth(fields_before);
            let path = path.ok_or_else(|| format!("git status named no file in: {record}"))?;
            status.changed.push(path.to_string());
        }
    }
    let head = head.ok_or("git status did not name the commit")?;
    status.head = Some(head).filter(|head| head != "(initial)");
    Ok(status)
}

#[cfg(test)]
#[path = "status_tests.rs"]
mod tests;
