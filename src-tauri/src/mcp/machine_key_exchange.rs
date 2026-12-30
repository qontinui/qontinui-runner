//! What web last ANSWERED to this device's machine-key (`dmk_`) exchange, and
//! what that answer says about a coord credential that no longer works.
//!
//! The exchange itself is `device_jwt_refresher::exchange_device_machine_key`.
//! Its refusal used to reach a log line only, so a device whose owner had lost
//! the tenant membership showed the same "sign in" reason as any other dark
//! device. Plan 2026-11-25-owner-not-member-refusal-surfaced-on-runner-health.
//!
//! The record holds refusal codes, an HTTP status and a time. It has no field
//! a token or a key could be put in.

use super::device_jwt_refresher::{CoordCredentialPosture, ExchangeRefusal};

/// One answer from web, and when it was received (unix seconds).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExchangeAnswer {
    /// Web returned a token. Set before the token is stored: a store failure
    /// or a tenant mismatch on this device is not a refusal by web.
    Minted { at: i64 },
    /// Web refused, with whichever codes the body named.
    Refused {
        at: i64,
        http_status: u16,
        refusal: ExchangeRefusal,
        /// The credential has worked again since ([`credential_works`]), so
        /// this refusal does not explain a later outage.
        outage_over: bool,
    },
}

/// The last answer, or `None` when no exchange in this process has ended in a
/// mint or a refusal. `None` is UNKNOWN, never "nothing was refused".
///
/// One record for every tenant slot: the exchange request names the device
/// alone, so the answer is about the device, whichever slot it was run for.
///
/// Process-wide in a build and per THREAD under test, so one test's exchange
/// cannot colour another test's posture. A `multi_thread` tokio test that
/// records on one worker and reads on another therefore sees UNKNOWN.
#[cfg(not(test))]
static LAST_ANSWER: std::sync::Mutex<Option<ExchangeAnswer>> = std::sync::Mutex::new(None);

#[cfg(test)]
thread_local! {
    static LAST_ANSWER: std::cell::RefCell<Option<ExchangeAnswer>> =
        const { std::cell::RefCell::new(None) };
}

fn store(answer: Option<ExchangeAnswer>) {
    #[cfg(not(test))]
    {
        *LAST_ANSWER.lock().unwrap_or_else(|e| e.into_inner()) = answer;
    }
    #[cfg(test)]
    LAST_ANSWER.with(|cell| *cell.borrow_mut() = answer);
}

/// Web returned a token, so an earlier refusal no longer holds.
pub(crate) fn record_minted() {
    store(Some(ExchangeAnswer::Minted {
        at: chrono::Utc::now().timestamp(),
    }));
}

/// Record a non-2xx answer, if it is a refusal. A 5xx, a 408 and a 429 are
/// not: web or coord could not judge the key just then, so the previous answer
/// still stands.
pub(crate) fn record_refused(status: reqwest::StatusCode, refusal: ExchangeRefusal) {
    use reqwest::StatusCode;
    if !status.is_client_error()
        || status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
    {
        return;
    }
    store(Some(ExchangeAnswer::Refused {
        at: chrono::Utc::now().timestamp(),
        http_status: status.as_u16(),
        refusal,
        outage_over: false,
    }));
}

/// The published posture answers again. A sign-in, a paired mint and a normal
/// refresh all get here without asking web to exchange the key, so an earlier
/// refusal stays on `/health` as the last answer, with its time, but is no
/// longer offered as the cause of an outage that starts later.
pub(crate) fn credential_works() {
    if let Some(ExchangeAnswer::Refused {
        at,
        http_status,
        refusal,
        outage_over: false,
    }) = last_answer()
    {
        store(Some(ExchangeAnswer::Refused {
            at,
            http_status,
            refusal,
            outage_over: true,
        }));
    }
}

/// The last recorded answer; `None` is UNKNOWN.
pub(crate) fn last_answer() -> Option<ExchangeAnswer> {
    #[cfg(not(test))]
    {
        LAST_ANSWER
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    #[cfg(test)]
    LAST_ANSWER.with(|cell| cell.borrow().clone())
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    store(None);
}

/// The cause and the remedy when web last refused the key because coord says
/// the device's owner is not a member of its tenant. Asking again does not get
/// past that, so it goes before the missing recoveries. The tenant is the
/// device's HOME tenant, which need not be the one the posture names, so the
/// text says which.
///
/// It explains a posture and never changes one. `None` for every other
/// refusal, while the held credential still works (nothing is broken yet, and
/// `/health` shows the refusal anyway), and on `dark`, which has a cause of
/// its own.
///
/// The text carries no time: a changed `detail` announces the banner again,
/// and the same refusal every pass is not news.
pub(crate) fn refusal_detail(
    posture: CoordCredentialPosture,
    last: Option<&ExchangeAnswer>,
) -> Option<String> {
    if !matches!(
        posture,
        CoordCredentialPosture::Expired
            | CoordCredentialPosture::Absent
            | CoordCredentialPosture::Unrefreshable
    ) {
        return None;
    }
    let Some(ExchangeAnswer::Refused {
        refusal,
        outage_over: false,
        ..
    }) = last
    else {
        return None;
    };
    if !refusal.is_owner_not_member() {
        return None;
    }
    Some(match refusal.coord_reason.as_deref() {
        Some("no_membership") => "device owner is no longer a member of the device's home \
                                  tenant (owner_not_member) — an admin of that tenant must \
                                  restore membership"
            .to_string(),
        Some("linked_operator_disabled") => {
            "the device owner's operator account is disabled (owner_not_member, \
             linked_operator_disabled) — an admin must enable that account again"
                .to_string()
        }
        other => format!(
            "coord does not accept the device owner as a member of the device's home \
             tenant (owner_not_member, {}) — an admin of that tenant must check that \
             membership",
            other.unwrap_or("no reason given")
        ),
    })
}

/// The `/health` `machineKeyExchange` block. Every key is always present;
/// `state` is `unknown`, `refused` or `minted`.
pub(crate) fn health_json() -> serde_json::Value {
    let last = last_answer();
    let (state, at, http_status, refusal) = match &last {
        None => ("unknown", None, None, None),
        Some(ExchangeAnswer::Minted { at }) => ("minted", Some(*at), None, None),
        Some(ExchangeAnswer::Refused {
            at,
            http_status,
            refusal,
            ..
        }) => ("refused", Some(*at), Some(*http_status), Some(refusal)),
    };
    serde_json::json!({
        "state": state,
        "at": at,
        "httpStatus": http_status,
        "code": refusal.and_then(|r| r.code.as_deref()),
        "coordCode": refusal.and_then(|r| r.coord_code.as_deref()),
        "coordReason": refusal.and_then(|r| r.coord_reason.as_deref()),
    })
}

#[cfg(test)]
mod tests {
    // The record is per thread under test, so each test here starts UNKNOWN.
    use super::super::device_jwt_refresher::DarkCause;
    use super::*;
    use reqwest::StatusCode;

    fn owner_not_member(coord_reason: Option<&str>) -> ExchangeRefusal {
        ExchangeRefusal {
            code: Some("coord_mint_rejected".into()),
            coord_code: Some("owner_not_member".into()),
            coord_reason: coord_reason.map(str::to_owned),
        }
    }

    #[test]
    fn health_is_unknown_then_refused_then_minted() {
        reset_for_test();
        assert_eq!(
            health_json(),
            serde_json::json!({
                "state": "unknown", "at": null, "httpStatus": null,
                "code": null, "coordCode": null, "coordReason": null,
            }),
            "before any exchange: UNKNOWN, with every key present"
        );

        let before = chrono::Utc::now().timestamp();
        record_refused(
            StatusCode::FORBIDDEN,
            owner_not_member(Some("no_membership")),
        );
        let refused = health_json();
        assert!(refused["at"].as_i64().is_some_and(|at| at >= before));
        assert_eq!(refused["state"], "refused");
        assert_eq!(refused["httpStatus"], 403);
        assert_eq!(refused["code"], "coord_mint_rejected");
        assert_eq!(refused["coordCode"], "owner_not_member");
        assert_eq!(refused["coordReason"], "no_membership");

        record_minted();
        let minted = health_json();
        assert_eq!(minted["state"], "minted");
        assert!(minted["at"].is_i64());
        for key in ["httpStatus", "code", "coordCode", "coordReason"] {
            assert!(minted[key].is_null(), "a mint clears {key}: {minted}");
        }
    }

    #[test]
    fn only_a_judgement_on_the_key_is_recorded() {
        let not_a_refusal = [
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
        ];
        reset_for_test();
        for status in not_a_refusal {
            record_refused(status, ExchangeRefusal::default());
            assert_eq!(last_answer(), None, "{status} leaves UNKNOWN");
        }

        // Any 4xx that judges the key is recorded, also without a code.
        for status in [StatusCode::UNAUTHORIZED, StatusCode::NOT_FOUND] {
            record_refused(status, ExchangeRefusal::default());
            assert_eq!(health_json()["httpStatus"], status.as_u16());
            assert_eq!(health_json()["state"], "refused");
        }

        record_refused(
            StatusCode::FORBIDDEN,
            owner_not_member(Some("no_membership")),
        );
        let refused = last_answer();
        for status in not_a_refusal {
            record_refused(status, ExchangeRefusal::default());
            assert_eq!(last_answer(), refused, "{status} erases nothing");
        }
    }

    #[test]
    fn the_detail_names_the_remedy_for_each_coord_reason() {
        let detail = |reason: Option<&str>| {
            let answer = ExchangeAnswer::Refused {
                at: 0,
                http_status: 403,
                refusal: owner_not_member(reason),
                outage_over: false,
            };
            refusal_detail(CoordCredentialPosture::Unrefreshable, Some(&answer))
                .expect("owner_not_member always has a detail")
        };
        assert_eq!(
            detail(Some("no_membership")),
            "device owner is no longer a member of the device's home tenant \
             (owner_not_member) — an admin of that tenant must restore membership"
        );
        let disabled = detail(Some("linked_operator_disabled"));
        assert!(disabled.contains("account is disabled"), "{disabled}");
        assert!(!disabled.contains("no longer a member"), "{disabled}");
        let other = detail(Some("something_new"));
        assert!(other.contains("something_new"), "{other}");
        assert!(!other.contains("no longer a member"), "{other}");
        assert!(detail(None).contains("no reason given"));
    }

    #[test]
    fn the_detail_explains_only_a_credential_that_is_gone() {
        let refused = ExchangeAnswer::Refused {
            at: 0,
            http_status: 403,
            refusal: owner_not_member(Some("no_membership")),
            outage_over: false,
        };
        for posture in [
            CoordCredentialPosture::Expired,
            CoordCredentialPosture::Absent,
            CoordCredentialPosture::Unrefreshable,
        ] {
            assert!(refusal_detail(posture, Some(&refused)).is_some());
            assert_eq!(refusal_detail(posture, None), None, "UNKNOWN names nothing");
            assert_eq!(
                refusal_detail(posture, Some(&ExchangeAnswer::Minted { at: 0 })),
                None
            );
            let revoked = ExchangeAnswer::Refused {
                at: 0,
                http_status: 403,
                refusal: ExchangeRefusal {
                    coord_code: Some("revoked".into()),
                    ..ExchangeRefusal::default()
                },
                outage_over: false,
            };
            assert_eq!(refusal_detail(posture, Some(&revoked)), None);
        }
        for posture in [
            CoordCredentialPosture::Live,
            CoordCredentialPosture::Expiring,
            CoordCredentialPosture::Dark(DarkCause::UpstreamRejected),
            CoordCredentialPosture::Dark(DarkCause::NoDefaultBinding),
        ] {
            assert_eq!(refusal_detail(posture, Some(&refused)), None, "{posture:?}");
        }
    }

    #[test]
    fn a_refusal_stops_explaining_once_the_credential_works_again() {
        let explained = || {
            refusal_detail(
                CoordCredentialPosture::Unrefreshable,
                last_answer().as_ref(),
            )
            .is_some()
        };
        reset_for_test();
        credential_works();
        assert_eq!(last_answer(), None, "it records no answer of its own");

        let refuse = || {
            record_refused(
                StatusCode::FORBIDDEN,
                owner_not_member(Some("no_membership")),
            )
        };
        refuse();
        assert!(explained());
        let shown = health_json();
        credential_works();
        assert!(!explained());
        assert_eq!(health_json(), shown, "/health still shows the last answer");
        refuse();
        assert!(explained(), "a new refusal explains again");
    }
}
