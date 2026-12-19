//! The coord HTTP client: one blocking request per call, every answer kept.
//!
//! A non-2xx is returned as an [`Answer`] rather than an error, because the
//! callers branch on it (a lease 404 means "not leasable by you", a 403
//! naming `bootstrap_credential_scope` means an anonymous credential, a 404
//! with no JSON body means the route is absent on this coord). Only a request
//! that got no HTTP answer at all is a [`DoorError::Transport`].
//!
//! The base is `$COORD_HTTP_URL`, else `https://coord.qontinui.io`, and it must
//! be `https://` or a `http://127.0.0.1` loopback: a bearer is never sent in
//! clear text off this host ([`check_base`]).

use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use super::credential::Bearer;
use crate::runner::DoorError;

pub const DEFAULT_COORD: &str = "https://coord.qontinui.io";

/// A coord answer body is small JSON; cap what is read.
const MAX_BODY_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Delete,
}

impl Method {
    fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Delete => "DELETE",
        }
    }
}

/// One HTTP answer: its status and its body, parsed as JSON when it is JSON
/// (`None` for an empty or non-JSON body, which is how an absent route reads).
#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    pub status: u16,
    pub body: Option<Value>,
}

impl Answer {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// The body's `code` field, when there is one.
    pub fn code(&self) -> Option<&str> {
        self.body.as_ref()?.get("code")?.as_str()
    }

    /// The body's `error` field, when there is one.
    pub fn error(&self) -> Option<&str> {
        self.body.as_ref()?.get("error")?.as_str()
    }
}

/// The one seam every coord read and write goes through, so a test can script
/// coord's answers.
pub trait CoordHttp {
    fn call(
        &self,
        method: Method,
        path: &str,
        bearer: &Bearer,
        body: Option<&Value>,
    ) -> Result<Answer, DoorError>;
}

/// `Ok(base)` when `base` may carry a bearer: `https://<host>`, or
/// `http://127.0.0.1[:port]`. A trailing `/` is dropped.
pub fn check_base(base: &str) -> Result<String, String> {
    let b = base.trim_end_matches('/');
    // The authority is everything up to the first `/`, `?` or `#`; one that
    // carries userinfo (`@`) names a different host than it appears to.
    let authority = |rest: &str| -> Option<String> {
        let a = rest.split(['/', '?', '#']).next().unwrap_or("");
        (!a.is_empty() && !a.contains('@') && !rest.contains('@')).then(|| a.to_string())
    };
    let ok = if let Some(rest) = b.strip_prefix("https://") {
        authority(rest).is_some()
    } else if let Some(rest) = b.strip_prefix("http://") {
        authority(rest).is_some_and(|a| {
            a == "127.0.0.1"
                || a.strip_prefix("127.0.0.1:").is_some_and(|p| {
                    !p.is_empty() && p.len() <= 5 && p.bytes().all(|c| c.is_ascii_digit())
                })
        }) && rest.split(['/', '?', '#']).count() == 1
    } else {
        false
    };
    if ok {
        Ok(b.to_string())
    } else {
        Err(format!(
            "coord base {b:?} is neither https:// nor a 127.0.0.1 loopback; no bearer is sent to it"
        ))
    }
}

/// The coord base this host talks to: `$COORD_HTTP_URL`, else
/// [`DEFAULT_COORD`], checked by [`check_base`].
pub fn coord_base() -> Result<String, String> {
    let raw = std::env::var("COORD_HTTP_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_COORD.to_string());
    check_base(raw.trim())
}

/// The real client: ureq over the platform TLS stack.
pub struct UreqCoord {
    base: String,
    agent: ureq::Agent,
}

impl UreqCoord {
    pub fn new(base: &str) -> Result<UreqCoord, String> {
        let base = check_base(base)?;
        let tls = native_tls::TlsConnector::new().map_err(|e| format!("tls: {e}"))?;
        Ok(UreqCoord {
            base,
            agent: ureq::AgentBuilder::new()
                .tls_connector(Arc::new(tls))
                .timeout_connect(Duration::from_secs(10))
                .timeout(Duration::from_secs(30))
                .build(),
        })
    }

    pub fn base(&self) -> &str {
        &self.base
    }
}

impl CoordHttp for UreqCoord {
    fn call(
        &self,
        method: Method,
        path: &str,
        bearer: &Bearer,
        body: Option<&Value>,
    ) -> Result<Answer, DoorError> {
        let url = format!("{}{path}", self.base);
        let req = self
            .agent
            .request(method.as_str(), &url)
            .set("Authorization", &bearer.header_value());
        let result = match body {
            Some(b) => req
                .set("Content-Type", "application/json")
                .send_string(&b.to_string()),
            None => req.call(),
        };
        let resp = match result {
            Ok(r) | Err(ureq::Error::Status(_, r)) => r,
            Err(ureq::Error::Transport(t)) => return Err(DoorError::Transport(t.to_string())),
        };
        let status = resp.status();
        let mut text = String::new();
        resp.into_reader()
            .take(MAX_BODY_BYTES)
            .read_to_string(&mut text)
            .map_err(|e| DoorError::Body(e.to_string()))?;
        Ok(Answer {
            status,
            body: serde_json::from_str(&text).ok(),
        })
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! A scripted coord: answers are looked up by `"<METHOD> <path>"` and
    //! every call is recorded with the tenant whose bearer carried it.
    use std::cell::RefCell;
    use std::collections::HashMap;

    use super::*;

    #[derive(Default)]
    pub struct Coord {
        /// Answers keyed `"<METHOD> <path>@<tenant>"`, falling back to
        /// `"<METHOD> <path>"`; each key's queue is consumed in order and its
        /// last answer repeats.
        pub answers: RefCell<HashMap<String, Vec<Result<Answer, DoorError>>>>,
        pub calls: RefCell<Vec<(String, String, Option<Value>)>>,
    }

    impl Coord {
        pub fn on(&self, key: &str, status: u16, body: Option<Value>) -> &Self {
            self.answers
                .borrow_mut()
                .entry(key.to_string())
                .or_default()
                .push(Ok(Answer { status, body }));
            self
        }

        pub fn fail(&self, key: &str, e: DoorError) -> &Self {
            self.answers
                .borrow_mut()
                .entry(key.to_string())
                .or_default()
                .push(Err(e));
            self
        }

        pub fn called(&self, prefix: &str) -> usize {
            self.calls
                .borrow()
                .iter()
                .filter(|(k, _, _)| k.starts_with(prefix))
                .count()
        }
    }

    impl CoordHttp for Coord {
        fn call(
            &self,
            method: Method,
            path: &str,
            bearer: &Bearer,
            body: Option<&Value>,
        ) -> Result<Answer, DoorError> {
            let key = format!("{} {path}", method.as_str());
            self.calls
                .borrow_mut()
                .push((key.clone(), bearer.tenant().to_string(), body.cloned()));
            let mut answers = self.answers.borrow_mut();
            let scoped = format!("{key}@{}", bearer.tenant());
            let q = if answers.contains_key(&scoped) {
                answers.get_mut(&scoped)
            } else {
                answers.get_mut(&key)
            };
            // An unscripted call is a test bug, never a plausible answer.
            match q {
                Some(q) if q.len() > 1 => q.remove(0),
                Some(q) if q.len() == 1 => q[0].clone(),
                _ => panic!("unscripted coord call: {scoped}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bearer_goes_only_to_https_or_the_loopback() {
        assert_eq!(
            check_base("https://coord.qontinui.io/").unwrap(),
            "https://coord.qontinui.io"
        );
        assert!(check_base("http://127.0.0.1:8080").is_ok());
        assert!(check_base("http://127.0.0.1").is_ok());
        for bad in [
            "http://coord.qontinui.io",
            "http://127.0.0.1.evil.example",
            "http://localhost:8080",
            "http://127.0.0.1:x@evil.example",
            "http://127.0.0.1:8080@evil.example",
            "https://user@evil.example",
            "http://127.0.0.1:80/x",
            "https://",
            "",
            "ftp://x",
        ] {
            assert!(check_base(bad).is_err(), "{bad} must be refused");
        }
    }

    #[test]
    fn the_answer_reads_code_and_error() {
        let a = Answer {
            status: 403,
            body: Some(serde_json::json!({"error": "no", "code": "bootstrap_credential_scope"})),
        };
        assert!(!a.ok());
        assert_eq!(a.code(), Some("bootstrap_credential_scope"));
        assert_eq!(a.error(), Some("no"));
        let empty = Answer {
            status: 404,
            body: None,
        };
        assert_eq!(empty.code(), None);
    }
}
