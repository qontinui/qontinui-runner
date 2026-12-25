//! What the closer reads from coord, every session under the credential of its
//! own organisation.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::Value;
use session_lifecycle::closing::{Ms, Read};
use uuid::Uuid;

use super::memory::Subject;
use super::standing::{Row, Status};
use super::Here;
use crate::auth::TenantScope;
use crate::mcp::session_work_status::{
    fetch, fetch_rows_for, ObservedRow, OperatorQuestion, StatusFetch, WaitingMessages,
};
use crate::session::session_lifecycle_store::TerminalSessionRecord;
use crate::session::tracking_health::SessionWorkStatus;

/// Coord's row of a session. `Known(None)`: coord answered and has none.
pub(super) type SessionRow = Read<Option<ObservedRow>>;

/// One JSON answer from coord. Anything but a 2xx is an error.
pub(super) async fn get(path: &str, tenant: TenantScope, limit: Duration) -> Result<Value, String> {
    let base = qontinui_runner_lib::profiles::connected_coord_base()
        .ok_or("this runner is not connected to a coord")?;
    let client = crate::coord_http::coord_client().ok_or("no HTTP client could be built")?;
    let url = format!("{}{path}", base.trim_end_matches('/'));
    // Reads the credential store, so not on the async executor.
    let request = crate::mcp::policy_tenant::build_off_runtime(move || {
        crate::coord_http::coord_get_for(client, url, tenant)
            .timeout(limit)
            .build()
            .map_err(|e| e.to_string())
    })
    .await?;
    let answer = client.execute(request).await.map_err(|e| e.to_string())?;
    let status = answer.status();
    if !status.is_success() {
        return Err(format!("coord answered {status}"));
    }
    answer.json().await.map_err(|e| e.to_string())
}

/// Where coord keeps a session, and the credential that reaches it there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Home {
    /// `None`: this runner knows of no row.
    pub subject: Option<Subject>,
    pub scope: TenantScope,
}

/// The home of the session of `record`. Its organisation is the one its row was
/// registered under, else the one its record names, else this computer's
/// default. May read the credential store: not on the async executor.
pub(super) fn home(here: &Here, record: &TerminalSessionRecord) -> Home {
    let registrar = here.registrar.as_ref();
    let row = registrar
        .and_then(|r| r.finish_row_for(record))
        .or(record.finish_coord_session_id);
    let registered = || {
        let described = here.registry.as_ref()?.describe_by_id(row?).ok()?;
        described.intent.tenant_id
    };
    let written = || Uuid::parse_str(record.tenant_id.as_deref()?.trim()).ok();
    let tenant = registrar
        .and_then(|r| r.recorded_tenant(&record.claude_session_id))
        .or_else(registered)
        .or_else(written);
    Home {
        subject: row.map(|session_id| Subject {
            session_id,
            tenant_id: tenant,
        }),
        scope: scope_of(tenant),
    }
}

/// The credential that reaches the sessions of an organisation. `None`: this
/// computer's default one. May read the credential store: not on the async
/// executor.
pub(super) fn scope_of(tenant: Option<Uuid>) -> TenantScope {
    match tenant {
        Some(_) => {
            TenantScope::for_bound_session(tenant, &crate::auth::device_holds_usable_binding_cached)
        }
        None => TenantScope::Device,
    }
}

/// Coord's row of every session in `asked`, with at most one request for the
/// default organisation and one for every other.
pub(super) async fn rows(asked: &[(String, TenantScope)]) -> HashMap<String, SessionRow> {
    let ids: Vec<String> = asked.iter().map(|(id, _)| id.clone()).collect();
    let first = fetch(&ids).await;
    let mut others: HashMap<Uuid, Vec<String>> = HashMap::new();
    let mut rows: HashMap<String, SessionRow> = HashMap::new();
    for (id, tenant) in asked {
        let row = under_the_default(&first, id);
        // Without a row there it may be another organisation's session.
        if let (Read::Known(None), TenantScope::Owned(tenant)) = (&row, tenant) {
            others.entry(*tenant).or_default().push(id.clone());
        }
        let row = match (row, tenant) {
            // Another organisation's, and this computer cannot ask for it.
            (Read::Known(None), TenantScope::Unbacked(_)) => Read::Unread,
            (row, _) => row,
        };
        rows.insert(id.clone(), row);
    }
    let default = crate::auth::default_binding_tenant();
    others.retain(|tenant, _| Some(*tenant) != default);
    let answers = others.into_iter().map(|(tenant, ids)| async move {
        let answer = fetch_rows_for(&ids, tenant).await;
        (ids, answer)
    });
    for (ids, answer) in futures::future::join_all(answers).await {
        for id in ids {
            let row = match &answer {
                Ok(found) => Read::Known(found.get(&id).cloned()),
                Err(_) => Read::Unread,
            };
            rows.insert(id, row);
        }
    }
    rows
}

fn under_the_default(answer: &StatusFetch, id: &str) -> SessionRow {
    match answer.rows_by_session_id.get(id) {
        Some(row) => Read::Known(Some(row.clone())),
        None if answer.degraded || answer.input_truncated => Read::Unread,
        None => Read::Known(None),
    }
}

/// What a row says about the finish.
pub(super) fn says(row: &ObservedRow) -> Row {
    let status = row.session_status.as_deref().map(SessionWorkStatus::parse);
    Row {
        status: match status {
            Some(SessionWorkStatus::Finished) => Status::Finished,
            Some(SessionWorkStatus::WaitingHuman) => Status::WaitingHuman,
            _ => Status::Other,
        },
        since: row.since_ms,
    }
}

/// Does the row read finished now? Without a row there is nothing to read.
pub(super) fn reads_finished(row: &SessionRow) -> Read<bool> {
    match row {
        Read::Known(Some(row)) => Read::Known(says(row).status == Status::Finished),
        Read::Known(None) | Read::Unread => Read::Unread,
    }
}

/// Is a question of this session to the operator open? A session coord has no
/// row for cannot be asked about, so that is `Unread` too: such a session is put
/// on the list and never closed.
pub(super) fn question(row: &SessionRow) -> Read<Option<&str>> {
    let Read::Known(Some(row)) = row else {
        return Read::Unread;
    };
    match &row.open_operator_question {
        OperatorQuestion::None => Read::Known(None),
        OperatorQuestion::Open { question_id, .. } => Read::Known(Some(question_id)),
        OperatorQuestion::Unread => Read::Unread,
    }
}

/// When the question was asked that is open. One without a time that can be read
/// is `Unread`, like everything [`question`] cannot read.
pub(super) fn question_asked(row: &SessionRow) -> Read<Option<Ms>> {
    let Read::Known(Some(row)) = row else {
        return Read::Unread;
    };
    match &row.open_operator_question {
        OperatorQuestion::None => Read::Known(None),
        OperatorQuestion::Open { asked_at, .. } => {
            let at = asked_at.as_deref().and_then(super::in_ms);
            at.map_or(Read::Unread, |at| Read::Known(Some(at)))
        }
        OperatorQuestion::Unread => Read::Unread,
    }
}

/// How many messages wait for the session, and the id of the oldest.
pub(super) fn messages(row: &SessionRow) -> Read<Option<(u64, &str)>> {
    let Read::Known(Some(row)) = row else {
        return Read::Unread;
    };
    match &row.waiting_messages {
        WaitingMessages::Read { count: 0, .. } => Read::Known(None),
        WaitingMessages::Read { count, message_ids } => {
            let oldest = message_ids.first().map_or("", String::as_str);
            Read::Known(Some((*count, oldest)))
        }
        WaitingMessages::Unread => Read::Unread,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::session_work_status::{degraded_fetch_for_test, fetch_from_body_for_test};
    use serde_json::json;

    fn row(status: &str, question: OperatorQuestion) -> ObservedRow {
        ObservedRow {
            session_status: Some(status.into()),
            since_ms: Some(7),
            open_operator_question: question,
            ..ObservedRow::default()
        }
    }

    #[test]
    fn no_row_and_no_answer_are_told_apart() {
        let body = json!({
            "statuses": {"a": {"session_status": null}}, "unknown": ["b"],
            "sessionBridgeColumnPresent": true
        });
        let read = fetch_from_body_for_test(body.clone(), 2);
        assert!(matches!(
            under_the_default(&read, "a"),
            Read::Known(Some(_))
        ));
        assert_eq!(under_the_default(&read, "b"), Read::Known(None));

        let mut cut = body;
        cut["input_truncated"] = json!(true);
        let cut = fetch_from_body_for_test(cut, 2);
        assert_eq!(under_the_default(&cut, "b"), Read::Unread);
        assert_eq!(
            under_the_default(&degraded_fetch_for_test("down"), "a"),
            Read::Unread
        );
    }

    #[test]
    fn the_words_of_a_row() {
        let none = || OperatorQuestion::None;
        for (word, status) in [
            ("finished", Status::Finished),
            ("done", Status::Finished),
            ("waiting_human", Status::WaitingHuman),
            ("working", Status::Other),
            ("a new word", Status::Other),
        ] {
            let read = says(&row(word, none()));
            assert_eq!((read.status, read.since), (status, Some(7)), "{word}");
        }
        assert_eq!(says(&ObservedRow::default()).status, Status::Other);
    }

    #[test]
    fn a_session_is_finished_at_coord_only_when_its_row_says_so() {
        let known = |word| Read::Known(Some(row(word, OperatorQuestion::None)));
        for (word, finished) in [("finished", true), ("working", false), ("blocked", false)] {
            assert_eq!(
                reads_finished(&known(word)),
                Read::Known(finished),
                "{word}"
            );
        }
        assert_eq!(reads_finished(&Read::Known(None)), Read::Unread);
        assert_eq!(reads_finished(&Read::Unread), Read::Unread);
    }

    #[test]
    fn a_question_is_none_only_when_coord_says_so() {
        let known = |question| Read::Known(Some(row("finished", question)));
        assert_eq!(question(&known(OperatorQuestion::None)), Read::Known(None));
        let open = |asked_at: Option<&str>| {
            known(OperatorQuestion::Open {
                question_id: "q".into(),
                asked_at: asked_at.map(str::to_string),
            })
        };
        assert_eq!(question(&open(None)), Read::Known(Some("q")));
        for unread in [
            known(OperatorQuestion::Unread),
            Read::Known(None),
            Read::Unread,
        ] {
            assert_eq!(question(&unread), Read::Unread);
            assert_eq!(question_asked(&unread), Read::Unread);
        }

        let none = known(OperatorQuestion::None);
        assert_eq!(question_asked(&none), Read::Known(None));
        let asked = open(Some("2026-12-24T10:02:00+00:00"));
        assert_eq!(question_asked(&asked), Read::Known(Some(1_798_106_520_000)));
        // Open, but nobody knows since when.
        assert_eq!(question_asked(&open(None)), Read::Unread);
        assert_eq!(question_asked(&open(Some("yesterday"))), Read::Unread);
    }

    #[test]
    fn messages_are_none_only_when_coord_says_so() {
        let known = |waiting_messages| {
            Read::Known(Some(ObservedRow {
                waiting_messages,
                ..row("working", OperatorQuestion::None)
            }))
        };
        let read = |count, ids: &[&str]| {
            let message_ids = ids.iter().map(|id| (*id).to_string()).collect();
            known(WaitingMessages::Read { count, message_ids })
        };
        assert_eq!(messages(&read(0, &[])), Read::Known(None));
        let two = read(2, &["old", "new"]);
        assert_eq!(messages(&two), Read::Known(Some((2, "old"))));
        for unread in [
            known(WaitingMessages::Unread),
            Read::Known(None),
            Read::Unread,
        ] {
            assert_eq!(messages(&unread), Read::Unread);
        }
    }
}
