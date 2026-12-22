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
//! PR 1 of 4 carried, PR 2 added the `adapters`, `paste` and `own_tasks`
//! modules below, and PR 3 adds the journal, the typed exit, the T43 residue
//! clear and the remedies under [`act`]. PR 4b adds the coord adapter
//! ([`coord`]: credentials, the id joins, the lease and the C3 writer) and the
//! `lease` subcommand. PR 4c adds [`verdict`]: `verdict --at-stop
//! <prepare_id>`, the close guard over every finished session at a restart's
//! stop, each verdict stamped with what it read and `not_cleared` unless every
//! stamp was read (the pending-message count including leased messages is
//! UNKNOWN on today's coord, so every verdict is `not_cleared` until coord
//! serves it), and the caller of [`act::remedy::rescue_draft`]. PR 4d adds
//! [`run`]: the SHADOW run loop (item 10), which decides every live pane every
//! two minutes, journals the decision and invokes no actuator. PR 1:
//!
//! - [`build_id`] — I1: the running build's `/health` `provenance` matched
//!   against the compiled-in `allowlist.toml`, the R3 self-retirement verdict,
//!   and the kernel `HostCaps` built from the match;
//! - [`runner`] — the blocking client for the runner's GET doors;
//! - [`witness`] — the VT composer witness and the `/exit` echo read;
//! - [`act`] — the actuators' home, holding for now only the dated backstop
//!   (architecture §9.5) that fails CI from 2027-02-01 while `act/` exists;
//!   PR 2 added the registry-gated paste ([`act::paste`]) and PR 3 the
//!   journal ([`act::journal`]), the typed exit ([`act::exit`]), the residue
//!   clear ([`act::residue`]), the remedies ([`act::remedy`]) and their seams
//!   ([`act::doors`]; no census is posted, only read) and the per-pane lock
//!   ([`act::pane_lock`]);
//! - [`adapters`] (PR 2) — the read-only `/proc` and Claude-file adapters;
//! - [`paste`] (PR 2) — lane L-c's five-conjunct admission predicate (E-PT1);
//! - [`own_tasks`] (PR 2) — a session's live background tasks, classified by
//!   the kernel, for `/finish-session` step 0.6.

pub mod act;
pub mod adapters;
pub mod build_id;
pub mod coord;
pub mod own_tasks;
pub mod paste;
pub mod run;
pub mod runner;
pub mod verdict;
pub mod witness;
