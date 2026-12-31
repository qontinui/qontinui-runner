//! The `hardware` key of a `reboot` event: whether the kernel logged hardware
//! errors during this boot, among them what the firmware kept from the
//! previous one (plan
//! `2026-12-31-devops-a-machine-crash-is-reported-as-an-ordinary-reboot-so-a-crashing-server-raises-no-alert`,
//! Phase 3).
//!
//! Those lines are readable by root only, so a root-run unit
//! (qontinui-claude-config) writes a summary of them at boot to
//! [`SUMMARY_PATH`], before any user service starts. The runner attaches it
//! when it describes the current boot, rebuilt field by field: a value outside
//! the wire contract is dropped, so no log text can ride along. A missing,
//! stale or unusable file is `unknown`, never "no hardware errors".

use std::io::Read;
use std::path::Path;

use serde_json::{json, Value};

/// Written by qontinui-claude-config's root unit.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const SUMMARY_PATH: &str = "/var/lib/qontinui-hardware-errors/summary.json";

/// The summary's own bound on `records`.
const MAX_RECORDS: usize = 32;
/// Far above a full summary (about 5 KiB); a larger file is not one.
const MAX_FILE_BYTES: u64 = 64 * 1024;

/// The key's value when there is no usable summary. PURE.
pub(crate) fn unknown(reason: &str) -> Value {
    json!({ "hardware_errors": "unknown", "reason": reason })
}

/// Read the summary at `path` for the boot `boot_id`. Blocking.
pub(crate) fn read(path: &Path, boot_id: Option<&str>) -> Value {
    match read_bounded(path) {
        Ok(Some(text)) => from_summary(&text, boot_id),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => unknown("no_summary_file"),
        Ok(None) | Err(_) => unknown("unreadable"),
    }
}

/// The file's text; `None` when it is not a regular file, is over
/// [`MAX_FILE_BYTES`] or is not UTF-8.
fn read_bounded(path: &Path) -> std::io::Result<Option<String>> {
    // Opening a FIFO would block, so the type is checked first.
    if !std::fs::metadata(path)?.is_file() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Ok(None);
    }
    Ok(String::from_utf8(bytes).ok())
}

/// `v` when it is one of `allowed`. PURE.
fn one_of<'a>(v: Option<&'a Value>, allowed: &[&str]) -> Option<&'a str> {
    v.and_then(Value::as_str).filter(|s| allowed.contains(s))
}

/// The wire object of a summary, or `unknown`. PURE.
fn from_summary(text: &str, boot_id: Option<&str>) -> Value {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return unknown("unreadable");
    };
    let (Some(1), Some(theirs), Some(hardware_errors)) = (
        v.get("schema").and_then(Value::as_u64),
        v.get("boot_id").and_then(Value::as_str).map(str::trim),
        one_of(
            v.get("hardware_errors"),
            &["reported", "none_reported", "unknown"],
        ),
    ) else {
        return unknown("unreadable");
    };
    let Some(boot_id) = boot_id.filter(|ours| ours.eq_ignore_ascii_case(theirs)) else {
        return unknown("stale_boot_id");
    };
    let reason = one_of(
        v.get("reason"),
        &["log_empty", "log_truncated", "read_failed"],
    )
    .filter(|_| hardware_errors == "unknown");
    let listed = v
        .get("records")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let records: Vec<Value> = listed.iter().filter_map(record).take(MAX_RECORDS).collect();
    let truncated = records.len() < listed.len()
        || v.get("records_truncated").and_then(Value::as_bool) == Some(true);
    json!({
        "schema": 1,
        "boot_id": boot_id,
        "hardware_errors": hardware_errors,
        "reason": reason,
        "previous_boot_errors": v.get("previous_boot_errors").and_then(Value::as_bool),
        "bert_table": one_of(v.get("bert_table"), &["present", "absent"]).unwrap_or("unknown"),
        "records": records,
        "records_truncated": truncated,
    })
}

/// One record, each field `null` (or `unknown`) where the summary's is not
/// what the contract says. PURE.
fn record(r: &Value) -> Option<Value> {
    let r = r.as_object()?;
    let text = |key: &str, max: usize, ok: fn(char) -> bool| {
        r.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= max && s.chars().all(ok))
    };
    Some(json!({
        "cpu": r.get("cpu").and_then(Value::as_u64),
        "bank": r.get("bank").and_then(Value::as_u64),
        "status": text("status", 18, |c| c == 'x' || c.is_ascii_hexdigit()),
        "severity": one_of(r.get("severity"), &["corrected", "uncorrected", "fatal"])
            .unwrap_or("unknown"),
        "core_cpus": text("core_cpus", 64, |c| matches!(c, '0'..='9' | ',' | '-')),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOOT: &str = "11111111-2222-4333-8444-555555555555";

    fn summary() -> Value {
        json!({
            "schema": 1,
            "boot_id": BOOT,
            "written_at": "2026-12-31T06:51:40Z",
            "hardware_errors": "reported",
            "reason": null,
            "previous_boot_errors": true,
            "bert_table": "present",
            "records": [
                {"cpu": 36, "bank": 5, "status": "0xbea0000000000108",
                 "severity": "corrected", "core_cpus": "36,100"},
                {"cpu": 100, "bank": null, "status": null,
                 "severity": "unknown", "core_cpus": null},
            ],
            "records_truncated": false,
        })
    }

    fn read_text(text: &str) -> Value {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("summary.json");
        std::fs::write(&path, text).unwrap();
        read(&path, Some(BOOT))
    }

    #[test]
    fn a_summary_of_this_boot_is_attached_without_its_write_time() {
        let mut want = summary();
        want.as_object_mut().unwrap().remove("written_at");
        assert_eq!(read_text(&summary().to_string()), want);
    }

    #[test]
    fn a_missing_file_is_unknown() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(
            read(&d.path().join("summary.json"), Some(BOOT)),
            json!({"hardware_errors": "unknown", "reason": "no_summary_file"})
        );
    }

    #[test]
    fn a_summary_of_another_boot_is_stale() {
        let stale = json!({"hardware_errors": "unknown", "reason": "stale_boot_id"});
        let mut s = summary();
        s["boot_id"] = json!("99999999-2222-4333-8444-555555555555");
        assert_eq!(read_text(&s.to_string()), stale);
        // An unreadable current boot id cannot vouch for a file either.
        assert_eq!(from_summary(&summary().to_string(), None), stale);
    }

    #[test]
    fn an_unusable_file_is_unreadable() {
        let unreadable = json!({"hardware_errors": "unknown", "reason": "unreadable"});
        let with = |key: &str, v: Value| {
            let mut s = summary();
            s[key] = v;
            s.to_string()
        };
        for text in [
            String::new(),
            "{\"schema\": 1,".to_string(),
            "[]".to_string(),
            with("schema", json!(2)),
            with("boot_id", json!(7)),
            with("hardware_errors", json!(false)),
            with("hardware_errors", json!("fine")),
        ] {
            assert_eq!(read_text(&text), unreadable, "{text}");
        }
        // Valid JSON for this boot, but over the size bound.
        let padded = with("padding", json!("x".repeat(MAX_FILE_BYTES as usize)));
        assert_eq!(read_text(&padded), unreadable);
        let d = tempfile::tempdir().unwrap();
        assert_eq!(read(d.path(), Some(BOOT)), unreadable, "a directory");
    }

    /// A value of the wrong type or shape is absent, and no free text gets
    /// through.
    #[test]
    fn members_outside_the_contract_are_dropped() {
        let mut s = summary();
        s["reason"] = json!("log_empty");
        s["previous_boot_errors"] = json!("yes");
        s["bert_table"] = json!(1);
        s["log"] = json!("mce: [Hardware Error]: raw line");
        s["records"] = json!([
            "raw line",
            {"cpu": -1, "bank": "5", "status": "raw line", "severity": "bad",
             "core_cpus": "36,100; raw", "extra": "raw line"},
        ]);
        let got = read_text(&s.to_string());
        assert_eq!(
            got,
            json!({
                "schema": 1,
                "boot_id": BOOT,
                "hardware_errors": "reported",
                "reason": null,
                "previous_boot_errors": null,
                "bert_table": "unknown",
                "records": [{"cpu": null, "bank": null, "status": null,
                             "severity": "unknown", "core_cpus": null}],
                "records_truncated": true,
            })
        );
        s["hardware_errors"] = json!("unknown");
        assert_eq!(read_text(&s.to_string())["reason"], "log_empty");
    }

    /// The contract's `core_cpus`: at most 64 of digits, `,` and `-`.
    #[test]
    fn core_cpus_follows_the_contracts_shape() {
        let read_back = |v: &str| {
            let mut s = summary();
            s["records"][0]["core_cpus"] = json!(v);
            read_text(&s.to_string())["records"][0]["core_cpus"].clone()
        };
        let longest = "1".repeat(64);
        for ok in ["36,100", "0-3,8", longest.as_str()] {
            assert_eq!(read_back(ok), json!(ok));
        }
        let over = "1".repeat(65);
        for bad in ["", "36, 100", "0x24", over.as_str()] {
            assert_eq!(read_back(bad), Value::Null, "{bad:?}");
        }
    }

    #[test]
    fn records_are_capped_and_say_so() {
        let mut s = summary();
        let one = s["records"][0].clone();
        s["records"] = json!(vec![one.clone(); MAX_RECORDS]);
        assert_eq!(read_text(&s.to_string())["records_truncated"], false);
        s["records"] = json!(vec![one; MAX_RECORDS + 1]);
        let got = read_text(&s.to_string());
        assert_eq!(got["records"].as_array().unwrap().len(), MAX_RECORDS);
        assert_eq!(got["records_truncated"], true);
    }
}
