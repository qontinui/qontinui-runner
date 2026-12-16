//! I8 at stop: `GET /coord/devices/me/drain`, read as "no drain on this device
//! but this run's own hold".
//!
//! The route (qontinui-coord `crates/coord/src/fleet_drain.rs`
//! `get_my_device_drain` / `MyDeviceDrainResponse`, mounted in `routes.rs`) is
//! device-principal only and always 200 once authorized:
//! `{device_id, as_of, state: "clear" | "drained" | "unreadable", until?,
//! reason?, dispatch_role?}` — the agent lane only, every tenant's drain
//! merged and the longest served. The restart self-hold writes its identity
//! into the reason as `restart-hold:<prepare_id>: <reason>`
//! (`device_self_hold.rs` `REASON_PREFIX`), so this run's own hold is a
//! `drained` whose reason is `restart-hold:<prepare_id>` followed by `:` or
//! nothing. The separator is required: `restart-hold:p1` must not claim
//! `restart-hold:p10: …`.
//!
//! LIMIT, inherited from the wire: the read-back serves ONE drain (the
//! longest, every tenant merged), so a foreign-tenant drain shorter than this
//! run's own hold is not visible here. An own hold therefore passes I8 only
//! on a device PROVEN single-tenant ([`proven_single_tenant`]); anywhere else
//! it reads UNKNOWN ([`OWN_HOLD_MULTI_TENANT`]).

use serde::Serialize;
use serde_json::Value;

use crate::coord::credential::{Bearer, Staged};
use crate::coord::http::{CoordHttp, Method};

pub const DRAIN_PATH: &str = "/coord/devices/me/drain";

/// Why an own hold is UNKNOWN on a device not proven single-tenant.
pub const OWN_HOLD_MULTI_TENANT: &str = "own hold served; a shorter foreign-tenant drain is \
     not observable on this wire (the device is not proven single-tenant)";

/// The device's drain, as I8 reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DrainRead {
    Clear,
    /// Drained by this run's own `restart-hold:<prepare_id>`.
    /// `single_tenant`: the device is proven bound to exactly one tenant, so
    /// the merged read-back cannot be hiding another tenant's drain.
    OwnHold {
        reason: String,
        single_tenant: bool,
    },
    /// Any other drain.
    Foreign {
        reason: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        until: Option<String>,
    },
    Unknown {
        reason: String,
    },
}

impl DrainRead {
    /// I8 holds: clear, or held only by this run on a device proven
    /// single-tenant.
    pub fn permits(&self) -> bool {
        matches!(
            self,
            DrainRead::Clear
                | DrainRead::OwnHold {
                    single_tenant: true,
                    ..
                }
        )
    }
}

/// Whether a drain reason is this run's own hold.
pub fn is_own_hold(reason: &str, prepare_id: &str) -> bool {
    let own = format!("restart-hold:{prepare_id}");
    reason == own || reason.starts_with(&format!("{own}:"))
}

/// Exactly one tenant: read from the device's bindings (not named by
/// `--tenant`), the library's own count (which counts the non-uuid entries
/// the list dropped) exactly 1 and its multiplicity read as not-multi, and
/// that one tenant staged with none left unstaged. An empty or unparseable
/// count or multi is not proven.
pub fn proven_single_tenant(staged: &Staged) -> bool {
    staged.tenants_from == "bindings"
        && staged.bindings_count == Some(1)
        && staged.bindings_multi == Some(false)
        && staged.bearers.len() == 1
        && staged.unstaged.is_empty()
}

/// Classify one 2xx body. `single_tenant` is [`proven_single_tenant`].
pub fn classify_drain(body: &Value, prepare_id: &str, single_tenant: bool) -> DrainRead {
    classify_drain_for(body, Some(prepare_id), single_tenant)
}

/// [`classify_drain`] for a caller that may hold no restart hold at all
/// (`prepare_id` `None`, the shadow run loop): every drain is then foreign.
pub fn classify_drain_for(
    body: &Value,
    prepare_id: Option<&str>,
    single_tenant: bool,
) -> DrainRead {
    let unknown = |r: String| DrainRead::Unknown { reason: r };
    match body.get("state").and_then(Value::as_str) {
        Some("clear") => DrainRead::Clear,
        Some("unreadable") => unknown("coord answered state: unreadable".into()),
        Some("drained") => match body.get("reason").and_then(Value::as_str) {
            Some(r) if prepare_id.is_some_and(|p| is_own_hold(r, p)) => DrainRead::OwnHold {
                reason: r.to_string(),
                single_tenant,
            },
            Some(r) => DrainRead::Foreign {
                reason: r.to_string(),
                until: body
                    .get("until")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            },
            // A drain whose owner cannot be read is not provably ours.
            None => DrainRead::Foreign {
                reason: "drained, with no reason served".into(),
                until: None,
            },
        },
        other => unknown(format!("state is {other:?}, not clear|drained|unreadable")),
    }
}

/// Read the device's drain under the first staged bearer coord answers. The
/// answer is per device (every tenant merged), so one 200 settles it.
pub fn read_drain(
    http: &dyn CoordHttp,
    bearers: &[Bearer],
    prepare_id: &str,
    single_tenant: bool,
) -> DrainRead {
    read_drain_for(http, bearers, Some(prepare_id), single_tenant)
}

/// [`read_drain`] for a caller that may hold no restart hold (`None`): any
/// drain on the device is then foreign, and I8 holds the close.
pub fn read_drain_for(
    http: &dyn CoordHttp,
    bearers: &[Bearer],
    prepare_id: Option<&str>,
    single_tenant: bool,
) -> DrainRead {
    if bearers.is_empty() {
        return DrainRead::Unknown {
            reason: "no coord credential is staged".into(),
        };
    }
    let mut failures = Vec::new();
    for b in bearers {
        match http.call(Method::Get, DRAIN_PATH, b, None) {
            Err(e) => failures.push(format!("under {}: {e}", b.tenant())),
            Ok(a) if a.ok() => {
                return match &a.body {
                    Some(body) => classify_drain_for(body, prepare_id, single_tenant),
                    None => DrainRead::Unknown {
                        reason: format!("a {} with no JSON body", a.status),
                    },
                }
            }
            // A 404/405 with no JSON body is the route absent on this coord.
            Ok(a) if matches!(a.status, 404 | 405) && a.body.is_none() => {
                return DrainRead::Unknown {
                    reason: format!("door_absent: GET {DRAIN_PATH} answered {}", a.status),
                }
            }
            Ok(a) => failures.push(format!(
                "under {} answered HTTP {}{}",
                b.tenant(),
                a.status,
                a.code().map(|c| format!(" ({c})")).unwrap_or_default()
            )),
        }
    }
    DrainRead::Unknown {
        reason: failures.join("; "),
    }
}
