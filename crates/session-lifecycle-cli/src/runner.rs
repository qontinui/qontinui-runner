//! The running runner's loopback HTTP doors, read with a blocking client.
//!
//! Always `http://127.0.0.1:<port>`, never `localhost`: the runner binds the
//! IPv4 loopback only, and Windows resolves `localhost` to `::1` first, so a
//! `localhost` probe pays a doomed IPv6 connect (or reads as a refusal).
//!
//! Every failure is a [`DoorError`] the caller must surface as UNKNOWN. No
//! read here substitutes a default for an answer it did not get.

use std::fmt;
use std::io::Read;
use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::build_id::HostOs;

pub const DEFAULT_PORT: u16 = 9876;

/// The pane buffer ring is 1 MiB; its base64 body is about 1.4 MiB. Cap well
/// above that, but bounded.
const MAX_BODY_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum DoorError {
    /// No HTTP answer: refused, timed out, reset.
    Transport(String),
    /// An HTTP answer that is not 2xx.
    Status(u16),
    /// A 2xx whose body could not be read or parsed.
    Body(String),
    /// A parsed body without the fields this read needs.
    Shape(String),
    /// The request was refused before sending (an id that is not a plain
    /// terminal id, say).
    Refused(String),
}

impl fmt::Display for DoorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DoorError::Transport(e) => write!(f, "transport: {e}"),
            DoorError::Status(s) => write!(f, "http {s}"),
            DoorError::Body(e) => write!(f, "unreadable body: {e}"),
            DoorError::Shape(e) => write!(f, "unexpected shape: {e}"),
            DoorError::Refused(e) => write!(f, "refused: {e}"),
        }
    }
}

/// One row of `GET /terminals` `data.terminals[]` (qontinui-schemas
/// `TerminalInfo`, serialized camelCase).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalRow {
    pub id: String,
    #[serde(default)]
    pub pid: Option<u32>,
    pub cols: u16,
    pub rows: u16,
    pub is_alive: bool,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub total_bytes_produced: Option<u64>,
}

/// `GET /terminals/{id}/buffer`, decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneBuffer {
    pub data: Vec<u8>,
    pub start_offset: u64,
    pub total_bytes_produced: Option<u64>,
}

pub struct Runner {
    base: String,
    agent: ureq::Agent,
}

impl Runner {
    pub fn new(port: u16) -> Runner {
        Runner {
            base: format!("http://127.0.0.1:{port}"),
            agent: ureq::AgentBuilder::new()
                // A loaded box's `/health` has been sampled at 10 s; size the
                // read timeout against that tail, not the median.
                .timeout_connect(Duration::from_secs(5))
                .timeout_read(Duration::from_secs(20))
                // And an overall bound on each request, so a peer that
                // trickles bytes cannot hold a read open past it.
                .timeout(Duration::from_secs(20))
                .build(),
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    fn get_json(&self, path: &str) -> Result<Value, DoorError> {
        let url = format!("{}{path}", self.base);
        read_json(self.agent.get(&url).call())
    }

    /// `POST <path>` with a JSON body. Used only by the actuators under
    /// [`crate::act`], each behind its own admission.
    pub(crate) fn post_json(&self, path: &str, body: &Value) -> Result<Value, DoorError> {
        let url = format!("{}{path}", self.base);
        read_json(
            self.agent
                .post(&url)
                .set("Content-Type", "application/json")
                .send_string(&body.to_string()),
        )
    }

    /// `GET /settings/device-info`: the RUNNER's own platform
    /// (`std::env::consts::OS` as the runner was built), which is the OS every
    /// pane, pid and path this CLI will read belongs to. Not the CLI's
    /// compile target: a WSL Linux CLI dialling a Windows runner must not
    /// present a `linux` cell. Unreadable or unrecognised is `Err` / `None`,
    /// which matches no allow-list cell.
    pub fn host_os(&self) -> Result<Option<HostOs>, DoorError> {
        let body = self.get_json("/settings/device-info")?;
        parse_platform(&body)
    }

    /// `GET /settings/device-info` `deviceId`: the journal's `<device>`.
    pub fn device_id(&self) -> Result<String, DoorError> {
        let body = self.get_json("/settings/device-info")?;
        envelope_data(&body)?
            .get("deviceId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| DoorError::Shape("data.deviceId is not a string".into()))
    }
}

impl Runner {
    /// `POST /terminals/{id}/write` with base64 `{data}`: raw bytes into the
    /// pane's PTY. Used only by the actuators under [`crate::act`].
    pub(crate) fn write_terminal(&self, terminal_id: &str, bytes: &[u8]) -> Result<(), DoorError> {
        check_terminal_id(terminal_id)?;
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        let body = self.post_json(
            &format!("/terminals/{terminal_id}/write"),
            &serde_json::json!({ "data": data }),
        )?;
        require_success(&body)
    }

    /// `DELETE /terminals/{id}`: removes the pane (and its residual shell).
    pub(crate) fn delete_terminal(&self, terminal_id: &str) -> Result<(), DoorError> {
        check_terminal_id(terminal_id)?;
        let url = format!("{}/terminals/{terminal_id}", self.base);
        match self.agent.delete(&url).call() {
            Ok(resp) => {
                // A 2xx with a body that says `success: false` is a refusal;
                // an empty or non-JSON 2xx body is a delete the status proves.
                let mut raw = Vec::new();
                let _ = resp
                    .into_reader()
                    .take(MAX_BODY_BYTES)
                    .read_to_end(&mut raw);
                match serde_json::from_slice::<Value>(&raw) {
                    Ok(v) if v.get("success").and_then(Value::as_bool) == Some(false) => {
                        Err(DoorError::Shape("envelope success is false".into()))
                    }
                    _ => Ok(()),
                }
            }
            Err(ureq::Error::Status(code, _)) => Err(DoorError::Status(code)),
            Err(ureq::Error::Transport(t)) => Err(DoorError::Transport(t.to_string())),
        }
    }

    /// `POST /sessions/{id}/finish {"finished": <bool>}`: the finish door;
    /// `false` is its undo (the revival remedy's first half).
    pub(crate) fn set_finished(&self, session_id: &str, finished: bool) -> Result<(), DoorError> {
        check_terminal_id(session_id)?;
        let body = self.post_json(
            &format!("/sessions/{session_id}/finish"),
            &serde_json::json!({ "finished": finished }),
        )?;
        require_success(&body)
    }

    /// `POST /control/sessions/resume {ids}`: carries no prompt, effort or
    /// ultracode (O8-3), which is why the remedy reports both as not applied.
    pub(crate) fn resume_sessions(&self, ids: &[String]) -> Result<(), DoorError> {
        for id in ids {
            check_terminal_id(id)?;
        }
        let body = self.post_json(
            "/control/sessions/resume",
            &serde_json::json!({ "ids": ids }),
        )?;
        require_success(&body)
    }
}

/// A write door's answer must say `success: true`; a 2xx that does not is not
/// a delivered write.
fn require_success(body: &Value) -> Result<(), DoorError> {
    if body.get("success").and_then(Value::as_bool) == Some(true) {
        Ok(())
    } else {
        Err(DoorError::Shape("envelope success is not true".into()))
    }
}

fn read_json(result: Result<ureq::Response, ureq::Error>) -> Result<Value, DoorError> {
    {
        let resp = match result {
            Ok(r) => r,
            Err(ureq::Error::Status(code, _)) => return Err(DoorError::Status(code)),
            Err(ureq::Error::Transport(t)) => return Err(DoorError::Transport(t.to_string())),
        };
        let mut body = Vec::new();
        resp.into_reader()
            .take(MAX_BODY_BYTES)
            .read_to_end(&mut body)
            .map_err(|e| DoorError::Body(e.to_string()))?;
        serde_json::from_slice(&body).map_err(|e| DoorError::Body(e.to_string()))
    }
}

impl Runner {
    /// `GET /health`, the whole body.
    pub fn health(&self) -> Result<Value, DoorError> {
        self.get_json("/health")
    }

    /// `GET /terminals`.
    pub fn terminals(&self) -> Result<Vec<TerminalRow>, DoorError> {
        parse_terminals(&self.get_json("/terminals")?)
    }

    /// `GET /terminals/{id}/buffer` (the default, base64 shape).
    pub fn buffer(&self, terminal_id: &str) -> Result<PaneBuffer, DoorError> {
        check_terminal_id(terminal_id)?;
        parse_buffer(&self.get_json(&format!("/terminals/{terminal_id}/buffer"))?)
    }
}

/// The runner's platform out of a `/settings/device-info` body.
pub fn parse_platform(body: &Value) -> Result<Option<HostOs>, DoorError> {
    let os = envelope_data(body)?
        .get("platform")
        .and_then(Value::as_str)
        .ok_or_else(|| DoorError::Shape("data.platform is not a string".into()))?;
    Ok(HostOs::from_os_str(os))
}

/// A terminal id goes into a URL path: allow only what the runner mints
/// (UUIDs) and nothing that could change the path.
pub fn check_terminal_id(id: &str) -> Result<(), DoorError> {
    let ok = !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(DoorError::Refused(format!("not a terminal id: {id:?}")))
    }
}

/// The runner's `ApiResponse` envelope: `{success: true, data: ...}`.
fn envelope_data(body: &Value) -> Result<&Value, DoorError> {
    if body.get("success").and_then(Value::as_bool) != Some(true) {
        return Err(DoorError::Shape("envelope success is not true".into()));
    }
    body.get("data")
        .ok_or_else(|| DoorError::Shape("envelope has no data".into()))
}

pub fn parse_terminals(body: &Value) -> Result<Vec<TerminalRow>, DoorError> {
    let rows = envelope_data(body)?
        .get("terminals")
        .and_then(Value::as_array)
        .ok_or_else(|| DoorError::Shape("data.terminals is not an array".into()))?;
    rows.iter()
        .map(|r| {
            serde_json::from_value::<TerminalRow>(r.clone())
                .map_err(|e| DoorError::Shape(format!("terminal row: {e}")))
        })
        .collect()
}

pub fn parse_buffer(body: &Value) -> Result<PaneBuffer, DoorError> {
    let inner = envelope_data(body)?;
    let b64 = inner
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| DoorError::Shape("data.data is not a base64 string".into()))?;
    let data = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| DoorError::Body(format!("base64: {e}")))?;
    // An absent start_offset is read as 0 the way witness.py's
    // `int(inner.get("start_offset") or 0)` reads it; a present one that is
    // not an integer is a shape error, never a 0.
    let start_offset = match inner.get("start_offset") {
        None | Some(Value::Null) => 0,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| DoorError::Shape("start_offset is not an integer".into()))?,
    };
    Ok(PaneBuffer {
        data,
        start_offset,
        total_bytes_produced: inner.get("total_bytes_produced").and_then(Value::as_u64),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn terminals_parse_the_runner_shape() {
        let body = json!({"success": true, "data": {"terminals": [{
            "cols": 120, "createdAt": 1795726089329u64,
            "id": "e5ca254f-4f70-41f2-be1a-e4c5184f749a", "isAlive": true,
            "pageId": "default", "pid": 3343454, "rows": 30,
            "title": "ecl1-2.1.332-bash-1", "totalBytesProduced": 0,
            "workingDir": "/home/x"}]}});
        let rows = parse_terminals(&body).expect("parses");
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].cols, rows[0].rows, rows[0].is_alive),
            (120, 30, true)
        );
    }

    #[test]
    fn a_terminals_body_without_the_envelope_is_a_shape_error() {
        assert!(matches!(
            parse_terminals(&json!({"terminals": []})),
            Err(DoorError::Shape(_))
        ));
        assert!(matches!(
            parse_terminals(&json!({"success": true, "data": {}})),
            Err(DoorError::Shape(_))
        ));
    }

    #[test]
    fn buffer_decodes_base64_and_offsets() {
        let body = json!({"success": true, "data": {
            "data": "G1s/MTA0OWhh", "start_offset": 7, "total_bytes_produced": 19}});
        let b = parse_buffer(&body).expect("parses");
        assert_eq!(b.data, b"\x1b[?1049ha");
        assert_eq!(b.start_offset, 7);
        assert_eq!(b.total_bytes_produced, Some(19));
    }

    #[test]
    fn a_bad_buffer_is_an_error_never_an_empty_buffer() {
        for body in [
            json!({"success": true, "data": {"data": "!!not base64!!"}}),
            json!({"success": true, "data": {"data": 5}}),
            json!({"success": true, "data": {"data": "", "start_offset": "x"}}),
            json!({"success": false, "data": {"data": ""}}),
        ] {
            assert!(parse_buffer(&body).is_err(), "{body}");
        }
    }

    #[test]
    fn platform_is_read_from_the_runner_not_the_compile_target() {
        let body = |os: &str| json!({"success": true, "data": {"platform": os, "deviceId": "x"}});
        assert_eq!(
            parse_platform(&body("windows")).expect("ok"),
            Some(HostOs::Windows)
        );
        assert_eq!(
            parse_platform(&body("linux")).expect("ok"),
            Some(HostOs::Linux)
        );
        // an OS no cell was measured on is unrecognised, not defaulted
        assert_eq!(parse_platform(&body("freebsd")).expect("ok"), None);
        for bad in [
            json!({"success": true, "data": {}}),
            json!({"success": true, "data": {"platform": 5}}),
            json!({"success": false, "data": {"platform": "linux"}}),
        ] {
            assert!(parse_platform(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn terminal_ids_cannot_change_the_path() {
        assert!(check_terminal_id("e5ca254f-4f70-41f2-be1a-e4c5184f749a").is_ok());
        for bad in ["", "../health", "a/b", "a?b", "a b"] {
            assert!(check_terminal_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_unreachable_runner_is_a_transport_error() {
        // Port 1 on the loopback: nothing listens there.
        let r = Runner::new(1);
        assert!(r.base().starts_with("http://127.0.0.1:"));
        assert!(matches!(r.health(), Err(DoorError::Transport(_))));
    }
}
