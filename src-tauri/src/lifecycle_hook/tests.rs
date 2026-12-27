use super::*;
use serde_json::json;

fn p(event: &'static str, extra: Value) -> HookPayload {
    let mut v = json!({ "hook_event_name": event, "session_id": "s" });
    v.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    project(event, v.to_string().as_bytes()).expect("projects")
}

fn signal(event: &'static str, extra: Value) -> Option<HookSignal> {
    match p(event, extra).meaning() {
        Meaning::Signal(s) => Some(s),
        Meaning::Failed { .. } | Meaning::DeliveryOnly => None,
    }
}

#[test]
fn lifecycle_hook_projection_keeps_only_bounded_identifiers() {
    let got = p(
        "Notification",
        json!({
            "notification_type": "permission_prompt",
            "message": "Claude needs your permission to use Bash",
            "prompt": "secret",
            "tool_input": { "command": "secret" },
            "error": "has spaces",
            "error_type": "rate_limit",
            "reason": "x".repeat(MAX_FIELD_CHARS + 1),
        }),
    );
    assert_eq!(got.notification_type.as_deref(), Some("permission_prompt"));
    assert_eq!(got.session_id.as_deref(), Some("s"));
    assert_eq!(
        got.error.as_deref(),
        Some("rate_limit"),
        "error, then error_type"
    );
    assert_eq!(got.reason, None, "over-long is dropped, never truncated");
    assert!(!format!("{got:?}").contains("secret"));
}

#[test]
fn lifecycle_hook_projection_refuses_oversize_and_malformed() {
    let big = vec![b' '; MAX_BODY_BYTES + 1];
    assert_eq!(project("Stop", &big), Err(ProjectionError::Oversize));
    for body in [
        "",
        "not json",
        "[]",
        "{}",
        r#"{"hook_event_name":"SessionEnd"}"#,
        r#"{"hook_event_name":7}"#,
    ] {
        assert_eq!(
            project("Stop", body.as_bytes()),
            Err(ProjectionError::Malformed),
            "{body}"
        );
    }
    assert_eq!(known_event("Stop"), Some("Stop"));
    assert_eq!(known_event("SessionStart"), None);
}

#[test]
fn lifecycle_hook_meaning_of_every_event() {
    use HookSignal as S;
    let none = json!({});
    assert_eq!(
        signal("UserPromptSubmit", none.clone()),
        Some(S::PromptSubmitted)
    );
    assert_eq!(signal("Stop", none.clone()), Some(S::TurnEnded));
    assert_eq!(signal("PreToolUse", none.clone()), Some(S::ToolActivity));
    assert_eq!(signal("PostToolUse", none.clone()), Some(S::ToolActivity));
    assert_eq!(signal("PreCompact", none.clone()), Some(S::CompactStarted));
    assert_eq!(signal("PostCompact", none.clone()), Some(S::CompactEnded));
    assert_eq!(signal("PermissionRequest", none.clone()), None, "D5");
    assert_eq!(signal("SubagentStop", none.clone()), None);
    assert_eq!(signal("Notification", none), None, "an untyped notice");
    let notice = |t: &str| signal("Notification", json!({ "notification_type": t }));
    assert_eq!(notice("permission_prompt"), Some(S::PermissionPrompt));
    assert_eq!(notice("idle_prompt"), Some(S::IdlePrompt));
    assert_eq!(notice("auth_success"), None);
    let end = |r: &str| signal("SessionEnd", json!({ "reason": r }));
    assert_eq!(end("clear"), Some(S::TurnEnded), "the process stays");
    assert_eq!(end("logout"), Some(S::Ended(EndReason::Logout)));
    assert_eq!(end("new-reason"), Some(S::Ended(EndReason::Other)));
    assert_eq!(
        p("StopFailure", json!({ "error": "rate_limit" })).meaning(),
        Meaning::Failed {
            error: Some("rate_limit".into())
        }
    );
}

#[test]
fn lifecycle_hook_a_subagents_event_claims_no_state() {
    for event in EVENTS {
        assert_eq!(
            p(event, json!({ "agent_id": "a1", "error": "rate_limit" })).meaning(),
            Meaning::DeliveryOnly,
            "{event}"
        );
    }
}

#[test]
fn hook_delivery_table() {
    let absent = |r: &str| HookDelivery::Absent { reason: r.into() };
    let e = DeliveryEvidence::default;
    assert_eq!(hook_delivery(&e(), 0), HookDelivery::Unknown);
    let cases = [
        (
            DeliveryEvidence {
                carrier: Carrier::WithoutHooks,
                ..e()
            },
            absent("route_not_served"),
        ),
        (
            DeliveryEvidence {
                carrier: Carrier::Missing,
                ..e()
            },
            absent("carrier_missing"),
        ),
        (
            DeliveryEvidence {
                carrier: Carrier::WithHooks,
                ..e()
            },
            HookDelivery::Unknown,
        ),
        (
            DeliveryEvidence {
                carrier: Carrier::WithHooks,
                shim_delivered: Some(true),
                ..e()
            },
            HookDelivery::Installed,
        ),
        (
            DeliveryEvidence {
                carrier: Carrier::WithHooks,
                shim_delivered: Some(false),
                ..e()
            },
            absent("settings_not_passed"),
        ),
        (
            DeliveryEvidence {
                shadowed_by: Some("disableAllHooks in user settings".into()),
                carrier: Carrier::WithHooks,
                ..e()
            },
            HookDelivery::Shadowed {
                by: "disableAllHooks in user settings".into(),
            },
        ),
    ];
    for (evidence, want) in cases {
        assert_eq!(hook_delivery(&evidence, 0), want, "{evidence:?}");
    }
}

#[test]
fn hook_delivery_silence_after_a_submit_is_absent_only_past_the_window() {
    let e = DeliveryEvidence {
        carrier: Carrier::WithHooks,
        shim_delivered: Some(true),
        unanswered_submit_ms: Some(1_000),
        ..Default::default()
    };
    assert_eq!(
        hook_delivery(&e, 1_000 + ABSENT_AFTER_SUBMIT_MS - 1),
        HookDelivery::Installed
    );
    assert_eq!(
        hook_delivery(&e, 1_000 + ABSENT_AFTER_SUBMIT_MS),
        HookDelivery::Absent {
            reason: "observed_silent".into()
        }
    );
}

#[test]
fn hook_delivery_an_arrived_event_beats_every_other_evidence() {
    let e = DeliveryEvidence {
        carrier: Carrier::Missing,
        shim_delivered: Some(false),
        last_event_ms: Some(5),
        unanswered_submit_ms: Some(1),
        shadowed_by: Some("x".into()),
    };
    let got = hook_delivery(&e, u64::MAX);
    assert_eq!(got, HookDelivery::Observed { last_event_ms: 5 });
    assert_eq!(
        serde_json::to_value(&got).unwrap(),
        json!({ "status": "observed", "lastEventMs": 5 })
    );
    assert_eq!(
        serde_json::to_value(HookDelivery::Unknown).unwrap(),
        json!({ "status": "unknown" })
    );
}

#[test]
fn hook_delivery_an_unprobed_version_is_an_annotation() {
    assert_eq!(unprobed_cli_version(None), None);
    assert_eq!(unprobed_cli_version(Some("2.1.358 (Claude Code)")), None);
    assert_eq!(unprobed_cli_version(Some("v9.9.9")), Some("9.9.9".into()));
}
