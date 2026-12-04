//! `qontinui-lifecycle`, the interim session-lifecycle host (plan
//! `2026-10-28-one-session-lifecycle-authority`, Phase 40, node P13-4).
//!
//! The interim host acts on a RUNNING runner build through that build's own
//! loopback doors, and decides through the kernel crate (`session-lifecycle`).
//! It is shadow by default, and acts only where the narrowing conjuncts allow:
//! this crate carries I1 (the allow-list of validated builds and cells,
//! [`build_id`]); I2 (the composer witness) is [`witness`], admitted by Phases
//! 52 and 54.
//!
//! PR 1 of 4 carries:
//!
//! - [`build_id`] — I1: the running build's `/health` `provenance` matched
//!   against the compiled-in `allowlist.toml`, the R3 self-retirement verdict,
//!   and the kernel `HostCaps` built from the match;
//! - [`runner`] — the blocking client for the runner's GET doors;
//! - [`witness`] — the VT composer witness and the `/exit` echo read;
//! - [`act`] — the actuators' home, holding for now only the dated backstop
//!   (architecture §9.5) that fails CI from 2027-02-01 while `act/` exists.

pub mod act;
pub mod build_id;
pub mod runner;
pub mod witness;
