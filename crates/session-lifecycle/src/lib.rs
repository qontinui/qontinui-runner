//! The session-lifecycle kernel (plan `2026-10-28-one-session-lifecycle-authority`,
//! Phase 37): the rules about a Claude Code session, as pure functions.
//!
//! - [`closing`]: whether the tab of a finished session closes. Nothing else
//!   here answers that.
//! - [`mod@decide`]: what a session needs next, to be continued, resumed,
//!   migrated, reported or left alone. [`guard`] reads whether anything of a
//!   finished session is still open, for a restart.
//! - [`evaluate`]: the axes both are read from, and what a restart brings back.
//! - [`mod@classify_child`] and [`stray`]: which child processes are a session's
//!   work, and which wait loops can never end. The runner's census reads the
//!   children of a finished session through the first.
//!
//! Nothing here performs I/O. The caller reads the process table, the command
//! lines (in each platform's [`Argv`] form) and a second, fresh table, and
//! passes all three in.
//!
//! **Out of scope here.** The interim-host narrowing conjuncts I2 (composer
//! witness), I3 (continuation-permit pacing), I4 (root-cwd move), I5 (close rate
//! limit) and I7 (tenant proof) belong to Phases 52 and 54, where the interim
//! host exists; this kernel carries only I1, I6 and I8 (see [`guard`]).

pub mod classify_child;
pub mod closing;
#[cfg(test)]
mod conformance;
pub mod decide;
pub mod evaluate;
pub mod guard;
pub mod model;
pub(crate) mod mutation;
#[cfg(test)]
mod properties;
pub mod state;
pub mod stray;
#[cfg(test)]
mod testkit;
pub mod verdict;

pub use classify_child::{
    classify_child, classify_child_with_strays, classify_session, classify_session_with_strays,
    Argv, ChildClass, ChildVerdict, Platform, ProcRow, ProcTable, SessionVerdict,
};
pub use decide::{
    closed_by_creator, decide, item_facts, operator_provenance, owed_facts, relayed_exit,
    resume_would_restore_schedule, Owed, BLOCKS_PER_HOUR, CONTINUE_WINDOW, MIGRATION_CAP,
    RESUME_ATTEMPTS_CAP,
};
pub use evaluate::*;
pub use guard::{evaluate as evaluate_guard, GuardReport};
pub use model::*;
pub use state::*;
pub use stray::{
    stray_verdict, FileFacts, NotStray, StrayClass, StrayContext, StrayEvidence, StrayFacts,
    StrayProc, StrayVerdict,
};
