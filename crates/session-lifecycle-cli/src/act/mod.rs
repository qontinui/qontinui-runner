//! The interim host's actuators: everything here writes to a pane, a session
//! or coord. PR 1 of Phase 40 carried only the dated backstop; PR 2 added the
//! registry-gated paste ([`paste`]); PR 3 adds the journal ([`journal`]), the
//! typed exit ([`exit`]), the T43 residue clear ([`residue`]), the remedies
//! ([`remedy`]) and the seams they act through ([`doors`]). Every one of them
//! lives under this module so the backstop covers them.
//!
//! **Architecture §9.5's dated backstop.** The interim actuators exist only
//! until build X's own close path ships. [`backstop::verdict`] fails from
//! 2027-02-01T00:00:00Z, and the test `interim_actuators_past_backstop` reads
//! the real clock, so the runner's CI turns red on that date while this module
//! still exists. The remedy is to delete `act/` (Phase 138), not to move the
//! date.
//!
//! **Every actuator is journal-then-lease.** Its intent is fsynced before the
//! lease is asked for, and the lease is coord's session-scope lease (Phase 26,
//! served; [`crate::coord::lease::CoordLease`]): no grant, no pane write. A
//! grant covers one pane until a margin before coord's expiry.

pub mod backstop;
pub mod doors;
pub mod exit;
pub mod journal;
pub mod pane_lock;
pub mod paste;
pub mod remedy;
pub mod residue;
