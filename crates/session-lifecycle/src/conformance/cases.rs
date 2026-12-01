//! GENERATED with the fixtures: one test per fixture file under
//! `fixtures/conformance/` (and one `#[ignore]`d test per fixture whose
//! mutation partner is not yet expressible in the kernel). The meta-tests in
//! the parent module check this list against the directory.

use super::Case;

pub(crate) const CASES: &[Case] = &[
    Case {
        file: "T01-b165b863",
        json: include_str!("../../fixtures/conformance/T01-b165b863.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T01-g2-revived",
        json: include_str!("../../fixtures/conformance/T01-g2-revived.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T01-g3-shells",
        json: include_str!("../../fixtures/conformance/T01-g3-shells.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T01-g7-dirty",
        json: include_str!("../../fixtures/conformance/T01-g7-dirty.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T02-64b6d1d4",
        json: include_str!("../../fixtures/conformance/T02-64b6d1d4.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T03-keepalive",
        json: include_str!("../../fixtures/conformance/T03-keepalive.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T04-11d283c5",
        json: include_str!("../../fixtures/conformance/T04-11d283c5.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T04-a71cc648",
        json: include_str!("../../fixtures/conformance/T04-a71cc648.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T04-finished",
        json: include_str!("../../fixtures/conformance/T04-finished.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T05-menu-parked",
        json: include_str!("../../fixtures/conformance/T05-menu-parked.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T05-menu-before-park",
        json: include_str!("../../fixtures/conformance/T05-menu-before-park.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T06-38ea7030-fleet",
        json: include_str!("../../fixtures/conformance/T06-38ea7030-fleet.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T06-38ea7030-shell",
        json: include_str!("../../fixtures/conformance/T06-38ea7030-shell.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T07-9bb2e358",
        json: include_str!("../../fixtures/conformance/T07-9bb2e358.json"),
        ignore: None,
        deferred_test: true,
    },
    Case {
        file: "T07-near",
        json: include_str!("../../fixtures/conformance/T07-near.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T08-countdown-armed",
        json: include_str!("../../fixtures/conformance/T08-countdown-armed.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T09-267118fa",
        json: include_str!("../../fixtures/conformance/T09-267118fa.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T10-attended",
        json: include_str!("../../fixtures/conformance/T10-attended.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T10-unattended",
        json: include_str!("../../fixtures/conformance/T10-unattended.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T11-460934fe",
        json: include_str!("../../fixtures/conformance/T11-460934fe.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T12-048f3a8e",
        json: include_str!("../../fixtures/conformance/T12-048f3a8e.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T12-63817cc8",
        json: include_str!("../../fixtures/conformance/T12-63817cc8.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T12-f116bbce",
        json: include_str!("../../fixtures/conformance/T12-f116bbce.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T13-shim-only",
        json: include_str!("../../fixtures/conformance/T13-shim-only.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T13-21033",
        json: include_str!("../../fixtures/conformance/T13-21033.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T14-deleted-cwd",
        json: include_str!("../../fixtures/conformance/T14-deleted-cwd.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T15-cl14-ladder",
        json: include_str!("../../fixtures/conformance/T15-cl14-ladder.json"),
        ignore: Some("decision surface lands in Phase 39: the CL-14 ladder replay with T15's ceiling recomputed under §2.1's R and pinned"),
        deferred_test: false,
    },
    Case {
        file: "T16-35a525cc",
        json: include_str!("../../fixtures/conformance/T16-35a525cc.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T16-7feeb9a9",
        json: include_str!("../../fixtures/conformance/T16-7feeb9a9.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T17-traceless-compaction",
        json: include_str!("../../fixtures/conformance/T17-traceless-compaction.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T18-armed",
        json: include_str!("../../fixtures/conformance/T18-armed.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T18-withdrawn",
        json: include_str!("../../fixtures/conformance/T18-withdrawn.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T19-09400142",
        json: include_str!("../../fixtures/conformance/T19-09400142.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T20-author-acts",
        json: include_str!("../../fixtures/conformance/T20-author-acts.json"),
        ignore: None,
        deferred_test: true,
    },
    Case {
        file: "T21-impeded",
        json: include_str!("../../fixtures/conformance/T21-impeded.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T22-operator-chat",
        json: include_str!("../../fixtures/conformance/T22-operator-chat.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T23-permit-holders",
        json: include_str!("../../fixtures/conformance/T23-permit-holders.json"),
        ignore: Some("literal pinned by E-SW1 (Phase 49)"),
        deferred_test: false,
    },
    Case {
        file: "T24-e3bb8ba6",
        json: include_str!("../../fixtures/conformance/T24-e3bb8ba6.json"),
        ignore: Some("decision surface lands in Phase 125: the reclaim executor's live-cwd / open-fd interlock (and Phase 126's lineage scratch root)"),
        deferred_test: false,
    },
    Case {
        file: "T25-first-verdict-hold",
        json: include_str!("../../fixtures/conformance/T25-first-verdict-hold.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T26-pending-message",
        json: include_str!("../../fixtures/conformance/T26-pending-message.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T27-peer-preempts",
        json: include_str!("../../fixtures/conformance/T27-peer-preempts.json"),
        ignore: None,
        deferred_test: true,
    },
    Case {
        file: "T28-subagent-finish",
        json: include_str!("../../fixtures/conformance/T28-subagent-finish.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T29-peer-misresolved",
        json: include_str!("../../fixtures/conformance/T29-peer-misresolved.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T30-next-move-e",
        json: include_str!("../../fixtures/conformance/T30-next-move-e.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T31-peer-after-finish",
        json: include_str!("../../fixtures/conformance/T31-peer-after-finish.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T32-cron-after-finish",
        json: include_str!("../../fixtures/conformance/T32-cron-after-finish.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T33-instance-replaced",
        json: include_str!("../../fixtures/conformance/T33-instance-replaced.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T34-wake-lost",
        json: include_str!("../../fixtures/conformance/T34-wake-lost.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T35-two-declines",
        json: include_str!("../../fixtures/conformance/T35-two-declines.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T35-stop-true",
        json: include_str!("../../fixtures/conformance/T35-stop-true.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T35-no-stalled",
        json: include_str!("../../fixtures/conformance/T35-no-stalled.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T36-unattributed-push",
        json: include_str!("../../fixtures/conformance/T36-unattributed-push.json"),
        ignore: None,
        deferred_test: true,
    },
    Case {
        file: "T37-fork-trailer",
        json: include_str!("../../fixtures/conformance/T37-fork-trailer.json"),
        ignore: Some("decision surface lands in Phase 56: ledger attribution never trusts a trailer alone (the fork head is unattributed, owner A4)"),
        deferred_test: false,
    },
    Case {
        file: "T38-dispute",
        json: include_str!("../../fixtures/conformance/T38-dispute.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T39-drain-exit",
        json: include_str!("../../fixtures/conformance/T39-drain-exit.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T40-per-head-verdict",
        json: include_str!("../../fixtures/conformance/T40-per-head-verdict.json"),
        ignore: None,
        deferred_test: true,
    },
    Case {
        file: "T41-healthy-route",
        json: include_str!("../../fixtures/conformance/T41-healthy-route.json"),
        ignore: None,
        deferred_test: true,
    },
    Case {
        file: "T42-own-exit-record",
        json: include_str!("../../fixtures/conformance/T42-own-exit-record.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T43-exit-residue",
        json: include_str!("../../fixtures/conformance/T43-exit-residue.json"),
        ignore: Some("decision surface lands in Phase 40: the interim CLI's journal-driven residue clear (session-lifecycle-cli)"),
        deferred_test: false,
    },
    Case {
        file: "T44-relayed-finish",
        json: include_str!("../../fixtures/conformance/T44-relayed-finish.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T45-ledger-modes",
        json: include_str!("../../fixtures/conformance/T45-ledger-modes.json"),
        ignore: None,
        deferred_test: true,
    },
    Case {
        file: "T46-strays-x",
        json: include_str!("../../fixtures/conformance/T46-strays-x.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T46-strays-interim",
        json: include_str!("../../fixtures/conformance/T46-strays-interim.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T46-beside-cargo",
        json: include_str!("../../fixtures/conformance/T46-beside-cargo.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T46-live-target",
        json: include_str!("../../fixtures/conformance/T46-live-target.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T47-restore-manifest",
        json: include_str!("../../fixtures/conformance/T47-restore-manifest.json"),
        ignore: None,
        deferred_test: true,
    },
    Case {
        file: "T48-c1-device-socket-end",
        json: include_str!("../../fixtures/conformance/T48-c1-device-socket-end.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T48-c3-forged-origin",
        json: include_str!("../../fixtures/conformance/T48-c3-forged-origin.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T48-c3-forged-writer",
        json: include_str!("../../fixtures/conformance/T48-c3-forged-writer.json"),
        ignore: None,
        deferred_test: true,
    },
    Case {
        file: "T48-c4-twin-graceful",
        json: include_str!("../../fixtures/conformance/T48-c4-twin-graceful.json"),
        ignore: None,
        deferred_test: true,
    },
    Case {
        file: "T48-c4-twin-force",
        json: include_str!("../../fixtures/conformance/T48-c4-twin-force.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T48-c6-relay-close",
        json: include_str!("../../fixtures/conformance/T48-c6-relay-close.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T48-c6-relay-close-stamped",
        json: include_str!("../../fixtures/conformance/T48-c6-relay-close-stamped.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T48-c8a-held",
        json: include_str!("../../fixtures/conformance/T48-c8a-held.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T48-c8b-cron",
        json: include_str!("../../fixtures/conformance/T48-c8b-cron.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T48-c8b-cron-10d",
        json: include_str!("../../fixtures/conformance/T48-c8b-cron-10d.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T48-c8c-wakeup",
        json: include_str!("../../fixtures/conformance/T48-c8c-wakeup.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T48-c8d-wakeup-passed",
        json: include_str!("../../fixtures/conformance/T48-c8d-wakeup-passed.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T48-c8e-owes-nothing",
        json: include_str!("../../fixtures/conformance/T48-c8e-owes-nothing.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T48-c8f-held-registrant",
        json: include_str!("../../fixtures/conformance/T48-c8f-held-registrant.json"),
        ignore: None,
        deferred_test: true,
    },
    Case {
        file: "T48-c2-source-force",
        json: include_str!("../../fixtures/conformance/T48-c2-source-force.json"),
        ignore: Some("decision surface lands in Phase 16 (R0b-2a/b: the source doors): a source, relay or target door, not a kernel input"),
        deferred_test: false,
    },
    Case {
        file: "T48-c5-no-sign-in",
        json: include_str!("../../fixtures/conformance/T48-c5-no-sign-in.json"),
        ignore: Some("decision surface lands in Phase 16 (R0b-2b: the twin): a source, relay or target door, not a kernel input"),
        deferred_test: false,
    },
    Case {
        file: "T48-c7-target-predates-r6-4",
        json: include_str!("../../fixtures/conformance/T48-c7-target-predates-r6-4.json"),
        ignore: Some("decision surface lands in Phase 16 (R0b-2's fallback) and Phase 141: a source, relay or target door, not a kernel input"),
        deferred_test: false,
    },
    Case {
        file: "T48-c9-lost-stamp",
        json: include_str!("../../fixtures/conformance/T48-c9-lost-stamp.json"),
        ignore: Some("decision surface lands in Phase 93 (R6-4): a source, relay or target door, not a kernel input"),
        deferred_test: false,
    },
    Case {
        file: "T48-c10-connect-rejected",
        json: include_str!("../../fixtures/conformance/T48-c10-connect-rejected.json"),
        ignore: Some("decision surface lands in Phase 16 (R0b-2b: the twin's connect handling): a source, relay or target door, not a kernel input"),
        deferred_test: false,
    },
    Case {
        file: "T49-c1-twin-attended",
        json: include_str!("../../fixtures/conformance/T49-c1-twin-attended.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T49-c1-twin-unattended",
        json: include_str!("../../fixtures/conformance/T49-c1-twin-unattended.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T49-c2-keep-ai-prune",
        json: include_str!("../../fixtures/conformance/T49-c2-keep-ai-prune.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T49-c2-reorganize",
        json: include_str!("../../fixtures/conformance/T49-c2-reorganize.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T49-c3-other-session",
        json: include_str!("../../fixtures/conformance/T49-c3-other-session.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T49-c3-unresolvable",
        json: include_str!("../../fixtures/conformance/T49-c3-unresolvable.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T49-c4-creator",
        json: include_str!("../../fixtures/conformance/T49-c4-creator.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T49-c4-creator-resumed-instance",
        json: include_str!("../../fixtures/conformance/T49-c4-creator-resumed-instance.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T49-c6-operator-hold",
        json: include_str!("../../fixtures/conformance/T49-c6-operator-hold.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T49-c7-commandbar",
        json: include_str!("../../fixtures/conformance/T49-c7-commandbar.json"),
        ignore: None,
        deferred_test: true,
    },
    Case {
        file: "T49-c8a-operator-typed",
        json: include_str!("../../fixtures/conformance/T49-c8a-operator-typed.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T49-c8b-peer-wrote",
        json: include_str!("../../fixtures/conformance/T49-c8b-peer-wrote.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T49-c8c-creator-only",
        json: include_str!("../../fixtures/conformance/T49-c8c-creator-only.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "T49-c5-no-door",
        json: include_str!("../../fixtures/conformance/T49-c5-no-door.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CR1-cron",
        json: include_str!("../../fixtures/conformance/E-CR1-cron.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CR1-loopi",
        json: include_str!("../../fixtures/conformance/E-CR1-loopi.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CR1-wake",
        json: include_str!("../../fixtures/conformance/E-CR1-wake.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CR1-stop2",
        json: include_str!("../../fixtures/conformance/E-CR1-stop2.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CR1-keep",
        json: include_str!("../../fixtures/conformance/E-CR1-keep.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CR1-keep2",
        json: include_str!("../../fixtures/conformance/E-CR1-keep2.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CR1-keep3",
        json: include_str!("../../fixtures/conformance/E-CR1-keep3.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CR1-keep4",
        json: include_str!("../../fixtures/conformance/E-CR1-keep4.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CR1-synth-api-error",
        json: include_str!("../../fixtures/conformance/E-CR1-synth-api-error.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CR1-synth-flag-unknown",
        json: include_str!("../../fixtures/conformance/E-CR1-synth-flag-unknown.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CR1-mix",
        json: include_str!("../../fixtures/conformance/E-CR1-mix.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CR1-mix2",
        json: include_str!("../../fixtures/conformance/E-CR1-mix2.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CR1-mix3",
        json: include_str!("../../fixtures/conformance/E-CR1-mix3.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CR1-mon2",
        json: include_str!("../../fixtures/conformance/E-CR1-mon2.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-LM1-limit",
        json: include_str!("../../fixtures/conformance/E-LM1-limit.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-LM1-auth",
        json: include_str!("../../fixtures/conformance/E-LM1-auth.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-LM1-t4-notification",
        json: include_str!("../../fixtures/conformance/E-LM1-t4-notification.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-LM1-notice-only",
        json: include_str!("../../fixtures/conformance/E-LM1-notice-only.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-LM1-t33-instance",
        json: include_str!("../../fixtures/conformance/E-LM1-t33-instance.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-LM1-reset-passed",
        json: include_str!("../../fixtures/conformance/E-LM1-reset-passed.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-LM1-t7-copies",
        json: include_str!("../../fixtures/conformance/E-LM1-t7-copies.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-LM1-hook-fired",
        json: include_str!("../../fixtures/conformance/E-LM1-hook-fired.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-LM1-hook-fired-finished",
        json: include_str!("../../fixtures/conformance/E-LM1-hook-fired-finished.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CU1-C1",
        json: include_str!("../../fixtures/conformance/E-CU1-C1.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CU1-C2",
        json: include_str!("../../fixtures/conformance/E-CU1-C2.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CU1-C3-C4",
        json: include_str!("../../fixtures/conformance/E-CU1-C3-C4.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CU1-C5",
        json: include_str!("../../fixtures/conformance/E-CU1-C5.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CU1-C6",
        json: include_str!("../../fixtures/conformance/E-CU1-C6.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CU1-C7",
        json: include_str!("../../fixtures/conformance/E-CU1-C7.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CU1-C8",
        json: include_str!("../../fixtures/conformance/E-CU1-C8.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CU1-C8b",
        json: include_str!("../../fixtures/conformance/E-CU1-C8b.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CU1-shared-primary-peer-wip",
        json: include_str!("../../fixtures/conformance/E-CU1-shared-primary-peer-wip.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CU1-C9",
        json: include_str!("../../fixtures/conformance/E-CU1-C9.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CU1-C12",
        json: include_str!("../../fixtures/conformance/E-CU1-C12.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CU1-C10",
        json: include_str!("../../fixtures/conformance/E-CU1-C10.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CU1-C11",
        json: include_str!("../../fixtures/conformance/E-CU1-C11.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CU1-C13",
        json: include_str!("../../fixtures/conformance/E-CU1-C13.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CU1-C14",
        json: include_str!("../../fixtures/conformance/E-CU1-C14.json"),
        ignore: None,
        deferred_test: false,
    },
    Case {
        file: "E-CU1-C15",
        json: include_str!("../../fixtures/conformance/E-CU1-C15.json"),
        ignore: None,
        deferred_test: false,
    },
];

#[test]
fn t01_b165b863() {
    super::check("T01-b165b863");
}

#[test]
fn t01_g2_revived() {
    super::check("T01-g2-revived");
}

#[test]
fn t01_g3_shells() {
    super::check("T01-g3-shells");
}

#[test]
fn t01_g7_dirty() {
    super::check("T01-g7-dirty");
}

#[test]
fn t02_64b6d1d4() {
    super::check("T02-64b6d1d4");
}

#[test]
fn t03_keepalive() {
    super::check("T03-keepalive");
}

#[test]
fn t04_11d283c5() {
    super::check("T04-11d283c5");
}

#[test]
fn t04_a71cc648() {
    super::check("T04-a71cc648");
}

#[test]
fn t04_finished() {
    super::check("T04-finished");
}

#[test]
fn t05_menu_parked() {
    super::check("T05-menu-parked");
}

#[test]
fn t05_menu_before_park() {
    super::check("T05-menu-before-park");
}

#[test]
fn t06_38ea7030_fleet() {
    super::check("T06-38ea7030-fleet");
}

#[test]
fn t06_38ea7030_shell() {
    super::check("T06-38ea7030-shell");
}

#[test]
fn t07_9bb2e358() {
    super::check("T07-9bb2e358");
}

#[test]
#[ignore = "mutation partner not expressible in the kernel: lands in Phase 99 (the Migrator re-submits the interrupted turn)"]
fn t07_9bb2e358_deferred_partner() {
    super::check_deferred("T07-9bb2e358");
}

#[test]
fn t07_near() {
    super::check("T07-near");
}

#[test]
fn t08_countdown_armed() {
    super::check("T08-countdown-armed");
}

#[test]
fn t09_267118fa() {
    super::check("T09-267118fa");
}

#[test]
fn t10_attended() {
    super::check("T10-attended");
}

#[test]
fn t10_unattended() {
    super::check("T10-unattended");
}

#[test]
fn t11_460934fe() {
    super::check("T11-460934fe");
}

#[test]
fn t12_048f3a8e() {
    super::check("T12-048f3a8e");
}

#[test]
fn t12_63817cc8() {
    super::check("T12-63817cc8");
}

#[test]
fn t12_f116bbce() {
    super::check("T12-f116bbce");
}

#[test]
fn t13_shim_only() {
    super::check("T13-shim-only");
}

#[test]
fn t13_21033() {
    super::check("T13-21033");
}

#[test]
fn t14_deleted_cwd() {
    super::check("T14-deleted-cwd");
}

#[test]
#[ignore = "decision surface lands in Phase 39: the CL-14 ladder replay with T15's ceiling recomputed under §2.1's R and pinned"]
fn t15_cl14_ladder() {
    super::check("T15-cl14-ladder");
}

#[test]
fn t16_35a525cc() {
    super::check("T16-35a525cc");
}

#[test]
fn t16_7feeb9a9() {
    super::check("T16-7feeb9a9");
}

#[test]
fn t17_traceless_compaction() {
    super::check("T17-traceless-compaction");
}

#[test]
fn t18_armed() {
    super::check("T18-armed");
}

#[test]
fn t18_withdrawn() {
    super::check("T18-withdrawn");
}

#[test]
fn t19_09400142() {
    super::check("T19-09400142");
}

#[test]
fn t20_author_acts() {
    super::check("T20-author-acts");
}

#[test]
#[ignore = "mutation partner not expressible in the kernel: lands in Phase 35 (C2's obligations read: the PR card's `rebase_block_disposition`)"]
fn t20_author_acts_deferred_partner() {
    super::check_deferred("T20-author-acts");
}

#[test]
fn t21_impeded() {
    super::check("T21-impeded");
}

#[test]
fn t22_operator_chat() {
    super::check("T22-operator-chat");
}

#[test]
#[ignore = "literal pinned by E-SW1 (Phase 49)"]
fn t23_permit_holders() {
    super::check("T23-permit-holders");
}

#[test]
#[ignore = "decision surface lands in Phase 125: the reclaim executor's live-cwd / open-fd interlock (and Phase 126's lineage scratch root)"]
fn t24_e3bb8ba6() {
    super::check("T24-e3bb8ba6");
}

#[test]
fn t25_first_verdict_hold() {
    super::check("T25-first-verdict-hold");
}

#[test]
fn t26_pending_message() {
    super::check("T26-pending-message");
}

#[test]
fn t27_peer_preempts() {
    super::check("T27-peer-preempts");
}

#[test]
#[ignore = "mutation partner not expressible in the kernel: lands in Phase 92 (the Closer's interlocks)"]
fn t27_peer_preempts_deferred_partner() {
    super::check_deferred("T27-peer-preempts");
}

#[test]
fn t28_subagent_finish() {
    super::check("T28-subagent-finish");
}

#[test]
fn t29_peer_misresolved() {
    super::check("T29-peer-misresolved");
}

#[test]
fn t30_next_move_e() {
    super::check("T30-next-move-e");
}

#[test]
fn t31_peer_after_finish() {
    super::check("T31-peer-after-finish");
}

#[test]
fn t32_cron_after_finish() {
    super::check("T32-cron-after-finish");
}

#[test]
fn t33_instance_replaced() {
    super::check("T33-instance-replaced");
}

#[test]
fn t34_wake_lost() {
    super::check("T34-wake-lost");
}

#[test]
fn t35_two_declines() {
    super::check("T35-two-declines");
}

#[test]
fn t35_stop_true() {
    super::check("T35-stop-true");
}

#[test]
fn t35_no_stalled() {
    super::check("T35-no-stalled");
}

#[test]
fn t36_unattributed_push() {
    super::check("T36-unattributed-push");
}

#[test]
#[ignore = "mutation partner not expressible in the kernel: lands in Phase 35 (C2's obligations read: a push the host's record shows that attribution does not cover -> Unknown(unattributed_push))"]
fn t36_unattributed_push_deferred_partner() {
    super::check_deferred("T36-unattributed-push");
}

#[test]
#[ignore = "decision surface lands in Phase 56: ledger attribution never trusts a trailer alone (the fork head is unattributed, owner A4)"]
fn t37_fork_trailer() {
    super::check("T37-fork-trailer");
}

#[test]
fn t38_dispute() {
    super::check("T38-dispute");
}

#[test]
fn t39_drain_exit() {
    super::check("T39-drain-exit");
}

#[test]
fn t40_per_head_verdict() {
    super::check("T40-per-head-verdict");
}

#[test]
#[ignore = "mutation partner not expressible in the kernel: lands in Phase 35 (C2's obligations read serves the per-head CI verdict, T40's cells)"]
fn t40_per_head_verdict_deferred_partner() {
    super::check_deferred("T40-per-head-verdict");
}

#[test]
fn t41_healthy_route() {
    super::check("T41-healthy-route");
}

#[test]
#[ignore = "mutation partner not expressible in the kernel: lands in Phase 135 (the kernel version the operator's ruling on P-1 selects, D-4)"]
fn t41_healthy_route_deferred_partner() {
    super::check_deferred("T41-healthy-route");
}

#[test]
fn t42_own_exit_record() {
    super::check("T42-own-exit-record");
}

#[test]
#[ignore = "decision surface lands in Phase 40: the interim CLI's journal-driven residue clear (session-lifecycle-cli)"]
fn t43_exit_residue() {
    super::check("T43-exit-residue");
}

#[test]
fn t44_relayed_finish() {
    super::check("T44-relayed-finish");
}

#[test]
fn t45_ledger_modes() {
    super::check("T45-ledger-modes");
}

#[test]
#[ignore = "mutation partner not expressible in the kernel: lands in Phase 65 (C2 reads ledger items only for heads first seen in the live interval; T45's cells)"]
fn t45_ledger_modes_deferred_partner() {
    super::check_deferred("T45-ledger-modes");
}

#[test]
fn t46_strays_x() {
    super::check("T46-strays-x");
}

#[test]
fn t46_strays_interim() {
    super::check("T46-strays-interim");
}

#[test]
fn t46_beside_cargo() {
    super::check("T46-beside-cargo");
}

#[test]
fn t46_live_target() {
    super::check("T46-live-target");
}

#[test]
fn t47_restore_manifest() {
    super::check("T47-restore-manifest");
}

#[test]
#[ignore = "mutation partner not expressible in the kernel: lands in Phase 102 (the restore rule's classes and the manifest reader emit it); Phase 112 (the restart executor stamps consumed_by_boot)"]
fn t47_restore_manifest_deferred_partner() {
    super::check_deferred("T47-restore-manifest");
}

#[test]
fn t48_c1_device_socket_end() {
    super::check("T48-c1-device-socket-end");
}

#[test]
fn t48_c3_forged_origin() {
    super::check("T48-c3-forged-origin");
}

#[test]
fn t48_c3_forged_writer() {
    super::check("T48-c3-forged-writer");
}

#[test]
#[ignore = "mutation partner not expressible in the kernel: lands in Phase 16 (R0b-2's source test: the kernel's ExitFacts carry no source stamp by construction)"]
fn t48_c3_forged_writer_deferred_partner() {
    super::check_deferred("T48-c3-forged-writer");
}

#[test]
fn t48_c4_twin_graceful() {
    super::check("T48-c4-twin-graceful");
}

#[test]
#[ignore = "mutation partner not expressible in the kernel: lands in Phase 16 (R0b-2's source test)"]
fn t48_c4_twin_graceful_deferred_partner() {
    super::check_deferred("T48-c4-twin-graceful");
}

#[test]
fn t48_c4_twin_force() {
    super::check("T48-c4-twin-force");
}

#[test]
fn t48_c6_relay_close() {
    super::check("T48-c6-relay-close");
}

#[test]
fn t48_c6_relay_close_stamped() {
    super::check("T48-c6-relay-close-stamped");
}

#[test]
fn t48_c8a_held() {
    super::check("T48-c8a-held");
}

#[test]
fn t48_c8b_cron() {
    super::check("T48-c8b-cron");
}

#[test]
fn t48_c8b_cron_10d() {
    super::check("T48-c8b-cron-10d");
}

#[test]
fn t48_c8c_wakeup() {
    super::check("T48-c8c-wakeup");
}

#[test]
fn t48_c8d_wakeup_passed() {
    super::check("T48-c8d-wakeup-passed");
}

#[test]
fn t48_c8e_owes_nothing() {
    super::check("T48-c8e-owes-nothing");
}

#[test]
fn t48_c8f_held_registrant() {
    super::check("T48-c8f-held-registrant");
}

#[test]
#[ignore = "mutation partner not expressible in the kernel: lands in Phase 90 (a) (coord honours a lifecycle hold: the held continuations wait undispatched)"]
fn t48_c8f_held_registrant_deferred_partner() {
    super::check_deferred("T48-c8f-held-registrant");
}

#[test]
#[ignore = "decision surface lands in Phase 16 (R0b-2a/b: the source doors): a source, relay or target door, not a kernel input"]
fn t48_c2_source_force() {
    super::check("T48-c2-source-force");
}

#[test]
#[ignore = "decision surface lands in Phase 16 (R0b-2b: the twin): a source, relay or target door, not a kernel input"]
fn t48_c5_no_sign_in() {
    super::check("T48-c5-no-sign-in");
}

#[test]
#[ignore = "decision surface lands in Phase 16 (R0b-2's fallback) and Phase 141: a source, relay or target door, not a kernel input"]
fn t48_c7_target_predates_r6_4() {
    super::check("T48-c7-target-predates-r6-4");
}

#[test]
#[ignore = "decision surface lands in Phase 93 (R6-4): a source, relay or target door, not a kernel input"]
fn t48_c9_lost_stamp() {
    super::check("T48-c9-lost-stamp");
}

#[test]
#[ignore = "decision surface lands in Phase 16 (R0b-2b: the twin's connect handling): a source, relay or target door, not a kernel input"]
fn t48_c10_connect_rejected() {
    super::check("T48-c10-connect-rejected");
}

#[test]
fn t49_c1_twin_attended() {
    super::check("T49-c1-twin-attended");
}

#[test]
fn t49_c1_twin_unattended() {
    super::check("T49-c1-twin-unattended");
}

#[test]
fn t49_c2_keep_ai_prune() {
    super::check("T49-c2-keep-ai-prune");
}

#[test]
fn t49_c2_reorganize() {
    super::check("T49-c2-reorganize");
}

#[test]
fn t49_c3_other_session() {
    super::check("T49-c3-other-session");
}

#[test]
fn t49_c3_unresolvable() {
    super::check("T49-c3-unresolvable");
}

#[test]
fn t49_c4_creator() {
    super::check("T49-c4-creator");
}

#[test]
fn t49_c4_creator_resumed_instance() {
    super::check("T49-c4-creator-resumed-instance");
}

#[test]
fn t49_c6_operator_hold() {
    super::check("T49-c6-operator-hold");
}

#[test]
fn t49_c7_commandbar() {
    super::check("T49-c7-commandbar");
}

#[test]
#[ignore = "mutation partner not expressible in the kernel: lands in Phase 15 (R0c: the webview's close-site roster)"]
fn t49_c7_commandbar_deferred_partner() {
    super::check_deferred("T49-c7-commandbar");
}

#[test]
fn t49_c8a_operator_typed() {
    super::check("T49-c8a-operator-typed");
}

#[test]
fn t49_c8b_peer_wrote() {
    super::check("T49-c8b-peer-wrote");
}

#[test]
fn t49_c8c_creator_only() {
    super::check("T49-c8c-creator-only");
}

#[test]
fn t49_c5_no_door() {
    super::check("T49-c5-no-door");
}

#[test]
fn e_cr1_cron() {
    super::check("E-CR1-cron");
}

#[test]
fn e_cr1_loopi() {
    super::check("E-CR1-loopi");
}

#[test]
fn e_cr1_wake() {
    super::check("E-CR1-wake");
}

#[test]
fn e_cr1_stop2() {
    super::check("E-CR1-stop2");
}

#[test]
fn e_cr1_keep() {
    super::check("E-CR1-keep");
}

#[test]
fn e_cr1_keep2() {
    super::check("E-CR1-keep2");
}

#[test]
fn e_cr1_keep3() {
    super::check("E-CR1-keep3");
}

#[test]
fn e_cr1_keep4() {
    super::check("E-CR1-keep4");
}

#[test]
fn e_cr1_synth_api_error() {
    super::check("E-CR1-synth-api-error");
}

#[test]
fn e_cr1_synth_flag_unknown() {
    super::check("E-CR1-synth-flag-unknown");
}

#[test]
fn e_cr1_mix() {
    super::check("E-CR1-mix");
}

#[test]
fn e_cr1_mix2() {
    super::check("E-CR1-mix2");
}

#[test]
fn e_cr1_mix3() {
    super::check("E-CR1-mix3");
}

#[test]
fn e_cr1_mon2() {
    super::check("E-CR1-mon2");
}

#[test]
fn e_lm1_limit() {
    super::check("E-LM1-limit");
}

#[test]
fn e_lm1_auth() {
    super::check("E-LM1-auth");
}

#[test]
fn e_lm1_t4_notification() {
    super::check("E-LM1-t4-notification");
}

#[test]
fn e_lm1_notice_only() {
    super::check("E-LM1-notice-only");
}

#[test]
fn e_lm1_t33_instance() {
    super::check("E-LM1-t33-instance");
}

#[test]
fn e_lm1_reset_passed() {
    super::check("E-LM1-reset-passed");
}

#[test]
fn e_lm1_t7_copies() {
    super::check("E-LM1-t7-copies");
}

#[test]
fn e_lm1_hook_fired() {
    super::check("E-LM1-hook-fired");
}

#[test]
fn e_lm1_hook_fired_finished() {
    super::check("E-LM1-hook-fired-finished");
}

#[test]
fn e_cu1_c1() {
    super::check("E-CU1-C1");
}

#[test]
fn e_cu1_c2() {
    super::check("E-CU1-C2");
}

#[test]
fn e_cu1_c3_c4() {
    super::check("E-CU1-C3-C4");
}

#[test]
fn e_cu1_c5() {
    super::check("E-CU1-C5");
}

#[test]
fn e_cu1_c6() {
    super::check("E-CU1-C6");
}

#[test]
fn e_cu1_c7() {
    super::check("E-CU1-C7");
}

#[test]
fn e_cu1_c8() {
    super::check("E-CU1-C8");
}

#[test]
fn e_cu1_c8b() {
    super::check("E-CU1-C8b");
}

#[test]
fn e_cu1_shared_primary_peer_wip() {
    super::check("E-CU1-shared-primary-peer-wip");
}

#[test]
fn e_cu1_c9() {
    super::check("E-CU1-C9");
}

#[test]
fn e_cu1_c12() {
    super::check("E-CU1-C12");
}

#[test]
fn e_cu1_c10() {
    super::check("E-CU1-C10");
}

#[test]
fn e_cu1_c11() {
    super::check("E-CU1-C11");
}

#[test]
fn e_cu1_c13() {
    super::check("E-CU1-C13");
}

#[test]
fn e_cu1_c14() {
    super::check("E-CU1-C14");
}

#[test]
fn e_cu1_c15() {
    super::check("E-CU1-C15");
}
