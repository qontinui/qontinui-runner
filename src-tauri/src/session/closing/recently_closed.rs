//! The list a person finds a closed session on, to open it again.

use super::Here;
use crate::session::session_lifecycle_store::TerminalSessionRecord;

/// The closer has just ended this session.
pub(super) async fn finished(_here: &Here, _record: &TerminalSessionRecord) {}

/// This session had finished and its tab did not survive the last restart.
pub(super) async fn ended_by_a_restart(_here: &Here, _record: &TerminalSessionRecord) {}
