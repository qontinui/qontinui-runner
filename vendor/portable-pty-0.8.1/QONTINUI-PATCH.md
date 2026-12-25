# portable-pty 0.8.1 — Qontinui patch

Upstream: wezterm `pty/` (crates.io `portable-pty` 0.8.1). Upstream `main` and
0.9.0 still carry the behaviour patched here.

## Delta (src/unix.rs, `close_random_fds`)

Skip fds that have `FD_CLOEXEC` set instead of closing every fd above 2.

## Why

`close_random_fds` runs in the forked child's `pre_exec`. std's `Command::spawn`
reports an exec failure to the parent through a close-on-exec pipe; closing that
pipe makes the failed-exec report impossible, so std aborts the child with
`fatal runtime error: assertion failed: output.write(&bytes).is_ok()` on the
pane's terminal, and the parent sees EOF and believes the spawn succeeded
(runner log: gate-continuation "never started", pty exited code 1).
Observed 6 times 2026-10-17..19 during `claude` reinstall windows.
CLOEXEC fds are closed by the kernel at a successful exec, so leaving them open
leaks nothing into the child program.

## Delta (src/win/psuedocon.rs, `PsuedoCon::spawn_command`)

A failed `CreateProcessW` returns `anyhow::Error::new(last_os_error).context(msg)`
instead of `bail!("{}", msg)`.

## Why

`bail!` turned the OS error into a string, so its raw code was lost. The pty
holder's spawn retry (`crates/pty-holder/src/pty.rs` `spawn_child_with_retry`,
plan `2026-11-24-runner-upgrades-itself-daily-keeping-sessions-alive-with-no-outage-and-automatic-rollback`
D7) classifies `ERROR_FILE_NOT_FOUND` / `ERROR_SHARING_VIOLATION` as transient
(the Claude CLI moves its binary aside while it reinstalls). With a string it
read every Windows launch failure as `other` and never retried. The message is
kept as context, so `{e}` and the `log::error!` line read as before (`{e:#}` now also appends the OS error once more). Guarded by
`crates/pty-holder` `pty_holder_windows_missing_program_is_retried` (Windows).

## What callers see

On Unix, a failed exec is now an `Err` from `spawn_command` instead of an `Ok`
whose pane dies at once, so it takes the spawn's error path rather than the
dead-pane path. (On Windows it was already an `Err`; the patch keeps its OS code.)
The PTY holder retries a transient one (`spawn_child_with_retry` in
`crates/pty-holder/src/pty.rs`) and reports what is left as `holder_error=child`,
which falls back to an in-process spawn.

## Files

This copy drops cargo's bookkeeping files `.cargo-ok` and `Cargo.toml.orig`
(the comment in `Cargo.toml` still names the second). Neither is crate source.

## Removing

Drop the `[patch.crates-io] portable-pty` entry in the root `Cargo.toml` and
delete this directory once an upstream release carries the same fix.
