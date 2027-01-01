//! The one way this runner posts a coord finding of its own, and reads what
//! coord made of it.
//!
//! The caller builds the request, because whose credential it carries is the
//! caller's to say. `session::coord_sync` is the one other place that posts
//! findings: it forwards what sessions wrote.

use serde_json::Value;

/// A proxy can refuse with a whole web page.
const REASON_MAX: usize = 1_000;

/// Where findings are posted, and read.
pub fn url(coord_base: &str) -> String {
    format!("{}/coord/agent-findings", coord_base.trim_end_matches('/'))
}

/// What one attempt came to. Only [`Answer::Confirmed`] means that coord has
/// the finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// coord's answer. Its row is an earlier one of this computer when the text
    /// was the same.
    Confirmed(Value),
    /// coord has no table for findings: a success without a row.
    NotStored(Option<String>),
    /// A success whose body does not say what became of the finding.
    Unreadable(String),
    Refused {
        status: u16,
        reason: String,
    },
    /// The connection failed, or no request could be made.
    NotSent(String),
}

/// Send a request that carries its credential and its body. One attempt.
pub async fn post(request: reqwest::RequestBuilder) -> Answer {
    let response = match request.send().await {
        Ok(response) => response,
        Err(e) => return Answer::NotSent(e.to_string()),
    };
    let status = response.status().as_u16();
    classify(status, response.text().await.map_err(|e| e.to_string()))
}

fn classify(status: u16, body: Result<String, String>) -> Answer {
    if !(200..300).contains(&status) {
        let reason = body.unwrap_or_else(|e| e);
        let reason = reason.chars().take(REASON_MAX).collect();
        return Answer::Refused { status, reason };
    }
    let answer: Value = match body.and_then(|b| serde_json::from_str(&b).map_err(|e| e.to_string()))
    {
        Ok(answer) => answer,
        Err(e) => return Answer::Unreadable(e),
    };
    match answer.get("posted").and_then(Value::as_bool) {
        Some(true) => Answer::Confirmed(answer),
        Some(false) => {
            let reason = answer.get("reason").and_then(Value::as_str);
            Answer::NotStored(reason.map(str::to_owned))
        }
        None if status == 201 => Answer::Confirmed(answer),
        None => Answer::Unreadable("it does not say whether it was stored".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::json;

    use super::*;

    /// Post to a server that gives this answer.
    async fn answered(status: u16, body: &'static str) -> Answer {
        let status = StatusCode::from_u16(status).unwrap();
        let door = axum::routing::post(move || async move { (status, body) });
        let app = axum::Router::new().route("/coord/agent-findings", door);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        post(reqwest::Client::new().post(url(&base)).json(&json!({}))).await
    }

    #[tokio::test]
    async fn only_a_stored_finding_is_confirmed() {
        assert_eq!(
            answered(201, r#"{"posted": true, "finding": {"finding_id": "a"}}"#).await,
            Answer::Confirmed(json!({"posted": true, "finding": {"finding_id": "a"}}))
        );
        assert_eq!(answered(201, "{}").await, Answer::Confirmed(json!({})));
        assert_eq!(
            answered(200, r#"{"posted": false, "reason": "no table"}"#).await,
            Answer::NotStored(Some("no table".to_owned()))
        );
        assert_eq!(
            answered(201, r#"{"posted": false}"#).await,
            Answer::NotStored(None)
        );
        for (status, body) in [(200, "{}"), (200, "it is"), (201, "")] {
            let answer = answered(status, body).await;
            assert!(matches!(answer, Answer::Unreadable(_)), "{answer:?}");
        }
        assert_eq!(
            answered(422, "too long").await,
            Answer::Refused {
                status: 422,
                reason: "too long".to_owned()
            }
        );
        let page = classify(413, Ok("ä".repeat(5_000)));
        let Answer::Refused { reason, .. } = page else {
            panic!("{page:?}");
        };
        assert_eq!(reason.chars().count(), 1_000);
    }

    #[tokio::test]
    async fn a_failed_connection_is_no_refusal() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let answer = post(reqwest::Client::new().post(url(&base))).await;
        assert!(matches!(answer, Answer::NotSent(_)), "{answer:?}");
    }

    /// A second way to post would have its own idea of what an answer means.
    #[test]
    fn findings_are_posted_from_here() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let (mut dirs, mut found) = (vec![src.clone()], Vec::new());
        while let Some(dir) = dirs.pop() {
            for file in std::fs::read_dir(dir).unwrap() {
                let path = file.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    if text.contains("}/coord/agent-findings\"") {
                        let path = path.strip_prefix(&src).unwrap();
                        found.push(path.to_string_lossy().replace('\\', "/"));
                    }
                }
            }
        }
        found.sort();
        assert_eq!(found, ["coord_findings.rs", "session/coord_sync.rs"]);
    }
}
