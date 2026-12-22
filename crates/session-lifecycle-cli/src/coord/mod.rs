//! The coord adapter (lifecycle plan Phase 40, PR 4b; Vet 2026-12-14 items
//! 1, 3, 4 and 6).
//!
//! - [`credential`] — one bearer per bound tenant, staged by ccfg's
//!   `ctc_stage_for_tenant` with the anonymous mint off;
//! - [`http`] — the coord client (https or loopback only);
//! - [`joins`] — terminal id → Claude session → the owning tenant and the
//!   current agent-session id (and, on [`crate::runner::Runner`], the
//!   `coord.sessions.id`);
//! - [`lease`] — coord's session-scope lease, both as the actuators' [`Lease`]
//!   and as the `lease take|renew|release` subcommand;
//! - [`CoordPosters`] — the C3 writer.
//!
//! **`door_absent` is no longer a compiled-in constant.** The lease (Phase 26)
//! and C3 (Phase 18) doors serve. The word is produced only for a door a call
//! finds absent on the coord this host talks to ([`lease`]), and for the C3
//! BODY, whose wire type is Phase 41's (`session_lifecycle::wire::C3Event`,
//! not on runner `main` yet): until it lands, [`CoordPosters::write_c3`]
//! answers `door_absent: wire (Phase 41)` and sends nothing, because a body of
//! this crate's own invention would fork the cross-repo contract Phase 41
//! pins. [`crate::act::doors::AbsentDoors`] survives only as a test double.
//!
//! [`Lease`]: crate::act::doors::Lease

pub mod credential;
pub mod http;
pub mod joins;
pub mod lease;

use crate::act::doors::{Posters, Refusal};

/// The C3 write, `POST /sessions/:id/lifecycle-events`.
pub struct CoordPosters;

/// The plan phase that builds the C3 wire type this writer is waiting on.
pub const C3_WIRE_PHASE: u32 = 41;

impl Posters for CoordPosters {
    fn write_c3(&self, _op_id: &str) -> Result<(), Refusal> {
        Err(Refusal {
            reason: format!("door_absent: wire (Phase {C3_WIRE_PHASE})"),
            door_absent: true,
            built_by_phase: Some(C3_WIRE_PHASE),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c3_waits_on_the_phase_41_wire_and_says_so() {
        let r = CoordPosters.write_c3("op").unwrap_err();
        assert!(r.door_absent);
        assert_eq!(r.reason, "door_absent: wire (Phase 41)");
        assert_eq!(r.built_by_phase, Some(41));
    }
}
