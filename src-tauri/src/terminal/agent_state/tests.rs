use super::*;

fn t(offset: u64) -> Timestamp {
    // Far past any `now()` this process can read, so an explicit stamp is
    // never earlier than one the slot took itself.
    Timestamp(4_000_000_000_000 + offset)
}

const CLAUDE: ProcIdentity = ProcIdentity {
    pid: 42,
    started_at: 7,
};

fn asking(at: u64) -> AgentStateSlot {
    let mut slot = AgentStateSlot::new("t");
    slot.note_event_from(CLAUDE, Some("s"), t(at));
    slot.observe_event(HookSignal::PermissionPrompt, t(at));
    slot
}

#[test]
fn agent_state_a_read_between_a_change_and_its_publish_swallows_nothing() {
    let mut slot = asking(0);
    assert_eq!(slot.row("t", t(1)).seq, 0);
    assert!(slot.take_change(t(1)));
    assert!(!slot.take_change(t(2)), "published once");
    assert_eq!(slot.row("t", t(2)).seq, 1);
    slot.observe_event(HookSignal::TurnEnded, t(3));
    assert!(slot.take_change(t(3)));
    assert_eq!(slot.row("t", t(3)).seq, 2);
}

#[test]
fn agent_state_only_input_that_can_answer_withdraws_an_ask() {
    for (bytes, answers) in [
        (&b"\x1b[A"[..], false),
        (b"\x1b[1;5B\x1bOB", false),
        (b"\x1b[I", false),
        (b"\x1b[<0;12;7M", false),
        (b"", false),
        (b"1", true),
        (b"\r", true),
        (b"\x1b", true),
        (b"\x1b[A\r", true),
        (b"\x1b[200~yes\x1b[201~", true),
    ] {
        assert_eq!(can_answer(bytes), answers, "{bytes:?}");
    }
    let mut slot = asking(0);
    slot.take_change(t(0));
    assert!(!slot.note_input(b"\x1b[B", t(10)));
    assert!(slot.verdict(t(10)).is_authoritative_permission_ask());
    assert!(slot.note_input(b"\r", t(20)));
    let v = slot.verdict(t(21));
    assert_eq!(v.state, AgentState::Working);
    assert!(!v.is_authoritative_permission_ask());
}

#[test]
fn agent_state_sideband_view_keeps_the_wind_down_vocabulary() {
    let mut slot = AgentStateSlot::new("t");
    assert_eq!(slot.last_sideband(), None);
    for (word, state) in [
        ("working", "working"),
        ("waiting_human", "needs_you"),
        ("stalled", "failed"),
        ("finished", "turn_ended"),
    ] {
        slot.observe_sideband(word, 1_234);
        let seen = slot.last_sideband().unwrap();
        assert_eq!((seen.state.as_str(), seen.set_at_ms), (word, 1_234));
        assert_eq!(slot.verdict(now()).state.as_str(), state);
        assert_eq!(slot.verdict(now()).source, Some(Source::Sideband));
    }
}

#[test]
fn agent_state_the_registry_is_asked_only_while_the_known_cli_waits() {
    let mut slot = asking(0);
    assert_eq!(slot.claim_registry_read(t(1)), Some(CLAUDE));
    assert_eq!(slot.claim_registry_read(t(2)), None, "claimed");
    slot.observe_registry("busy", None, t(3));
    assert!(
        !slot.verdict(t(4)).is_authoritative_permission_ask(),
        "a busy CLI withdraws keystroke authority"
    );
    slot.observe_event(HookSignal::TurnEnded, t(5));
    assert_eq!(slot.claim_registry_read(t(REGISTRY_RECHECK_MS * 2)), None);
}

#[test]
fn hook_delivery_a_silent_submit_reads_absent_until_an_event_arrives() {
    use qontinui_runner_lib::lifecycle_hook::ABSENT_AFTER_SUBMIT_MS;
    let mut slot = AgentStateSlot::new("t");
    slot.delivery.carrier = Carrier::WithHooks;
    slot.note_beacon(true, t(0));
    assert_eq!(slot.row("t", t(0)).hook_delivery, HookDelivery::Installed);
    slot.note_prompt_submitted(t(0));
    let late = t(ABSENT_AFTER_SUBMIT_MS);
    assert_eq!(
        slot.row("t", late).hook_delivery,
        HookDelivery::Absent {
            reason: "observed_silent".into()
        }
    );
    slot.note_event_from(CLAUDE, Some("s"), late);
    assert!(matches!(
        slot.row("t", late).hook_delivery,
        HookDelivery::Observed { .. }
    ));
    assert!(!slot.claim_delivery_check(late), "nothing left to look for");
}

#[test]
fn agent_state_wire_row_is_camel_case_and_unknown_is_explicit() {
    let v = serde_json::to_value(AgentStateSlot::new("t").row("t", t(0))).unwrap();
    assert_eq!(v["terminalId"], "t");
    assert_eq!(v["verdict"]["state"], "unknown");
    assert_eq!(v["verdict"]["sinceMs"], serde_json::Value::Null);
    assert_eq!(v["hookDelivery"]["status"], "unknown");
    assert_eq!(v["lastSeenAgeMs"], serde_json::json!({}));

    let v = serde_json::to_value(asking(0).row("t", t(50))).unwrap();
    assert_eq!(v["verdict"]["state"], "needs_you");
    assert_eq!(v["verdict"]["reason"], "permission");
    assert_eq!(v["verdict"]["confidence"], "authoritative");
    assert_eq!(v["lastSeenAgeMs"]["hook"], 50);
}

#[test]
fn agent_state_stamps_cross_to_wall_time_by_age() {
    assert_eq!(to_wall(Timestamp(90), Timestamp(100), 5_000), 4_990);
    assert_eq!(to_wall(Timestamp(110), Timestamp(100), 5_000), 5_000);
    assert_eq!(from_wall(4_990, Timestamp(100), 5_000), Timestamp(90));
    assert!(now() <= now());
}

#[test]
fn hook_delivery_shadow_inspection_reads_the_key_where_the_cli_honours_it() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str, body: &str| {
        let p = dir.path().join(name);
        std::fs::write(&p, body).unwrap();
        p
    };
    let off = file("off.json", r#"{"disableAllHooks":true}"#);
    let managed = file("managed.json", r#"{"allowManagedHooksOnly":true}"#);
    let clean = file("clean.json", r#"{"disableAllHooks":false}"#);
    let broken = file("broken.json", "{");
    let missing = dir.path().join("missing.json");
    assert_eq!(
        settings_shadow(&[
            ("user settings", missing),
            ("project settings", broken),
            ("local project settings", off)
        ])
        .as_deref(),
        Some("disableAllHooks in local project settings")
    );
    assert_eq!(settings_shadow(&[("user settings", managed.clone())]), None);
    assert_eq!(
        settings_shadow(&[("user settings", clean), (MANAGED, managed)]).as_deref(),
        Some("allowManagedHooksOnly in managed settings")
    );
}

#[test]
fn hook_delivery_cli_version_parse() {
    assert_eq!(
        parse_cli_version("2.1.358 (Claude Code)\n").as_deref(),
        Some("2.1.358")
    );
    for junk in ["", "claude: not found", "12"] {
        assert_eq!(parse_cli_version(junk), None, "{junk}");
    }
}

/// Two answerers of one dialog: the second types nothing. And no answer goes
/// to a pane only its screen says is asking, or one asking something else.
#[test]
fn a_permission_ask_is_answered_once_and_only_when_an_event_raised_it() {
    let at = now();
    let ask = |reason| {
        let mut slot = AgentStateSlot::new("t");
        slot.observe_event(HookSignal::Ask(reason), at);
        slot
    };
    let mut slot = ask(NeedsYouReason::Permission);
    let id = ask_id(&slot.verdict(at)).unwrap();
    assert!(!slot.take_permission_ask(id + 1, at), "another ask");
    assert!(slot.take_permission_ask(id, at));
    assert!(!slot.take_permission_ask(id, at), "already answered");
    let mut question = ask(NeedsYouReason::Question);
    assert_eq!(ask_id(&question.verdict(at)), None);
    assert!(!question.take_permission_ask(id, at));

    let mut inferred = AgentStateSlot::new("t");
    inferred.observe_webview(
        WebviewReading::Regex {
            state: WebviewState::ApprovalShaped,
        },
        at,
    );
    assert!(matches!(
        inferred.verdict(at).state,
        AgentState::NeedsYou { .. }
    ));
    assert!(!inferred.take_permission_ask(at.0, at));
}

/// The shapes the webview sends (`agentTruth.ts` `AgentObservation`).
#[test]
fn a_webview_reading_parses_from_its_wire_shape() {
    let parse = |json: &str| serde_json::from_str::<WebviewReading>(json);
    assert_eq!(
        parse(r#"{"source":"regex","state":"question_shaped"}"#).unwrap(),
        WebviewReading::Regex {
            state: WebviewState::QuestionShaped
        }
    );
    assert_eq!(
        parse(r#"{"source":"screen_stability","busy":true}"#).unwrap(),
        WebviewReading::ScreenStability { busy: true }
    );
    assert!(
        parse(r#"{"source":"hook","state":"working"}"#).is_err(),
        "a webview cannot speak as a hook"
    );
}

#[test]
fn only_a_rate_limit_an_event_reported_counts_as_a_limit_stop() {
    let at = now();
    let mut slot = AgentStateSlot::new("t");
    slot.observe_event(HookSignal::TurnFailed(FailureWord("overloaded")), at);
    assert!(!slot.stopped_at_limit(at));
    slot.observe_event(HookSignal::TurnFailed(FailureWord("rate_limited")), at);
    assert!(slot.stopped_at_limit(at));
    slot.observe_event(HookSignal::PromptSubmitted, at);
    assert!(!slot.stopped_at_limit(at));
}

/// Every process in the pane holds the pad's key; only the conversation the
/// pane's own CLI reported may raise or settle an ask.
#[test]
fn the_pad_speaks_only_for_the_panes_own_conversation() {
    let ask = HookSignal::Ask(NeedsYouReason::Permission);
    let mut slot = AgentStateSlot::new("t");
    slot.observe_pad(ask, Some("s"), t(0));
    assert_eq!(slot.verdict(t(1)).state, AgentState::Unknown, "none known");
    assert!(slot.note_event_from(CLAUDE, Some("s"), t(2)));
    assert!(
        !slot.note_event_from(CLAUDE, Some("s"), t(3)),
        "the same one"
    );
    for nested in [Some("other"), None] {
        slot.observe_pad(ask, nested, t(4));
        assert_eq!(slot.verdict(t(5)).state, AgentState::Unknown);
    }
    slot.observe_pad(ask, Some("s"), t(6));
    assert!(slot.verdict(t(7)).is_authoritative_permission_ask());
}

#[test]
fn an_event_the_pads_ask_overtook_does_not_clear_it() {
    let mut slot = asking(10);
    slot.observe_event(HookSignal::ToolActivity, t(5));
    assert!(slot.verdict(t(11)).is_authoritative_permission_ask());
    slot.observe_event(HookSignal::ToolActivity, t(20));
    assert_eq!(slot.verdict(t(21)).state, AgentState::Working);
}

#[test]
fn an_ask_whose_answer_was_not_written_is_open_again() {
    let mut slot = asking(0);
    let open = |slot: &AgentStateSlot, at| ask_id(&slot.verdict(at)).unwrap();
    let first = open(&slot, t(10));
    assert!(slot.take_permission_ask(first, t(10)));
    slot.restore_permission_ask(t(20));
    assert!(slot.verdict(t(21)).is_authoritative_permission_ask());

    assert!(!slot.take_permission_ask(first, t(30)), "a stale judgement");
    let again = open(&slot, t(30));
    assert!(slot.take_permission_ask(again, t(30)));
    slot.observe_event(HookSignal::TurnEnded, t(40));
    slot.restore_permission_ask(t(50));
    assert_eq!(slot.verdict(t(51)).state, AgentState::TurnEnded);
}

#[test]
fn a_launch_beacon_revives_only_an_ended_pane() {
    let mut slot = asking(0);
    slot.note_beacon(true, t(1));
    assert!(slot.verdict(t(2)).is_authoritative_permission_ask());
    let why = session_lifecycle::verdict::EndReason::Other;
    slot.observe_event(HookSignal::Ended(why), t(3));
    slot.note_beacon(false, t(4));
    let ended = AgentState::Ended { why };
    assert_eq!(
        slot.verdict(t(4)).state,
        ended,
        "no hook would end this one"
    );
    slot.note_beacon(true, t(4));
    assert_eq!(slot.verdict(t(5)).state, AgentState::Starting);
}

#[test]
fn a_quiet_grid_is_read_once() {
    use qontinui_runner_lib::wind_down::GridIdle as Seen;
    let mut slot = asking(0);
    slot.observe_grid(Seen::Idle { since_ms: 5 }, t(10));
    let first = slot.grid_idle;
    slot.observe_grid(Seen::Idle { since_ms: 5 }, t(99));
    assert_eq!(slot.grid_idle, first);
}

/// A killed `claude` sends no `SessionEnd`; its ask must not outlive it.
#[test]
fn a_gone_claude_takes_its_ask_with_it() {
    let mut slot = asking(0);
    slot.delivery.last_event_ms = Some(1);
    let ask = ask_id(&slot.verdict(t(1))).unwrap();
    assert_eq!(slot.claim_liveness_check(t(1)), Some(CLAUDE));
    assert_eq!(slot.claim_liveness_check(t(2)), None, "claimed");
    let other = ProcIdentity {
        started_at: 8,
        ..CLAUDE
    };
    slot.note_gone(other, t(3));
    assert!(slot.verdict(t(4)).is_authoritative_permission_ask());
    assert!(slot.delivery.last_event_ms.is_some());
    slot.note_gone(CLAUDE, t(5));
    assert_eq!(
        slot.delivery.last_event_ms, None,
        "no evidence for the next"
    );
    assert!(matches!(slot.verdict(t(6)).state, AgentState::Ended { .. }));
    assert!(!slot.take_permission_ask(ask, t(6)));
    assert_eq!(slot.claim_liveness_check(t(LIVENESS_RECHECK_MS * 2)), None);
}

#[test]
fn still_runs_tells_gone_from_unknown() {
    let no_processes = ProcessSnapshot {
        stale: false,
        ..ProcessSnapshot::default()
    };
    let table = |stale, times: &[(u32, i64)], names: &[(u32, &str)]| ProcessSnapshot {
        stale,
        parent_map: [(1, vec![2])].into_iter().collect(),
        creation_times: times.iter().copied().collect(),
        names: names.iter().map(|(p, n)| (*p, (*n).into())).collect(),
        ..ProcessSnapshot::default()
    };
    let claude = &[(42, "claude.exe")];
    for (table, want) in [
        (table(false, &[(42, 7)], claude), Some(true)),
        // A clock step, and a large one.
        (table(false, &[(42, 12)], claude), Some(true)),
        (table(false, &[(42, 900)], claude), None),
        (table(false, &[(42, 900)], &[(42, "node")]), None),
        (table(false, &[(42, 900)], &[(42, "bash")]), Some(false)),
        (table(false, &[], &[]), Some(false)),
        (table(false, &[], claude), None),
        (table(false, &[(42, 0)], claude), None),
        (table(true, &[(42, 7)], claude), None),
        (ProcessSnapshot::default(), None),
        (no_processes, None),
    ] {
        assert_eq!(still_runs(CLAUDE, &table), want);
    }
}

/// `busy` written before the ask is no news about it, however late it is read.
#[test]
fn the_registry_is_dated_by_its_own_record() {
    let at = now();
    let mut slot = AgentStateSlot::new("t");
    slot.note_event_from(CLAUDE, Some("s"), at);
    slot.observe_event(HookSignal::PermissionPrompt, at);
    let before = i64::try_from(wall_ms()).unwrap() - 60_000;
    slot.observe_registry("busy", Some(before), at);
    assert!(slot.verdict(at).is_authoritative_permission_ask());
    let later = Timestamp(at.0 + 1_000);
    slot.observe_registry("busy", None, later);
    assert!(!slot.verdict(later).is_authoritative_permission_ask());
}

#[test]
fn a_late_event_of_the_last_conversation_does_not_rename_this_one() {
    let mut slot = asking(0);
    assert!(slot.note_event_from(CLAUDE, Some("new"), t(20)));
    assert!(!slot.note_event_from(CLAUDE, Some("s"), t(10)));
    slot.observe_event(HookSignal::PromptSubmitted, t(20));
    slot.observe_pad(
        HookSignal::Ask(NeedsYouReason::Permission),
        Some("new"),
        t(30),
    );
    assert!(slot.verdict(t(31)).is_authoritative_permission_ask());
}

#[test]
fn hook_delivery_starts_over_with_the_next_claude() {
    let mut slot = asking(0);
    slot.observe_event(HookSignal::Ended(EndReason::Other), t(1));
    slot.note_beacon(false, t(2));
    assert!(!matches!(
        slot.row("t", t(3)).hook_delivery,
        HookDelivery::Observed { .. }
    ));
}
