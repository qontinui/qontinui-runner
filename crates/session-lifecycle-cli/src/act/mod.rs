//! The interim host's actuators: everything here writes to a pane, a session
//! or coord. PR 1 of Phase 40 carried only the dated backstop; PR 2 adds the
//! registry-gated paste ([`paste`]); the typed exit and the remedies arrive in
//! later PRs, and every one of them lives under this module so the backstop
//! covers them.
//!
//! **Architecture §9.5's dated backstop.** The interim actuators exist only
//! until build X's own close path ships. [`backstop::verdict`] fails from
//! 2027-02-01T00:00:00Z, and the test `interim_actuators_past_backstop` reads
//! the real clock, so the runner's CI turns red on that date while this module
//! still exists. The remedy is to delete `act/` (Phase 138), not to move the
//! date.

pub mod backstop;
pub mod paste;
