//! Read-only adapters over the host the CLI runs on: `/proc` ([`proc`]) and
//! Claude Code's files ([`files`]). Neither writes anything, and neither
//! reads the runner's internals: the runner is reached only through its
//! loopback doors ([`crate::runner`]).
//!
//! Both are parameterised on a root directory (`/proc`, a config dir) so a
//! test can lay out a fake tree.

pub mod files;
pub mod proc;
