//! Regression guard: `main.rs`'s Tauri command router hands every command to
//! the command threads (`src/command_lane.rs`) and runs none itself.
//!
//! Tauri calls the router on the window thread, so a command run there holds
//! the window for as long as it takes (plan
//! `2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread`:
//! 22 to 27 s for one lookup over 3,000 past sessions). A router that calls a
//! handler directly compiles, passes every other test, and freezes the window
//! only where a command happens to be slow.
//!
//! Lexical, like the other guards here.

mod common;

use qontinui_runner_lib::command_lane::TERMINAL_STREAM;

fn source(path: &str) -> String {
    std::fs::read_to_string(common::runner_src_tauri().join(path)).expect("the file is readable")
}

#[test]
fn the_router_runs_no_command_itself() {
    let main = source("src/main.rs");
    assert_eq!(main.matches(".invoke_handler(").count(), 1);

    let (_, builder) = main.split_once(".invoke_handler(").unwrap();
    let (_, router) = builder
        .split_once("move |invoke: tauri::ipc::Invoke<tauri::Wry>| -> bool {")
        .expect("the router closure follows the command list");
    let (before, submit) = router
        .split_once("command_lane::global().submit(")
        .expect("the router no longer hands commands to the command threads");
    let mut open = 1;
    let closed = submit.find(|c| {
        open += i32::from(c == '(') - i32::from(c == ')');
        open == 0
    });
    let (submitted, after) = submit.split_at(closed.expect("the call ends"));

    for handler in ["group(invoke)", "inner(invoke)"] {
        assert!(
            !before.contains(handler),
            "`{handler}` runs a command on the window thread"
        );
        assert_eq!(submitted.matches(handler).count(), 1, "{handler}");
    }
    let (rest, _) = after.split_once('}').unwrap();
    let rest: String = rest.split_whitespace().collect();
    assert_eq!(rest, ");true", "the router does something after the submit");
}

/// A name that matches no command would send that command to the other thread
/// without a word, and an `async` command runs on neither: both lose the order
/// of what is typed. The two of the clipboard have to be `async`, because they
/// may wait for another program. The page keeps those in order
/// (`src/lib/clipboard.ts`).
#[test]
fn every_command_of_the_terminal_stream_is_a_plain_command() {
    let terminals = source("src/commands/terminal.rs");
    let clipboard = source("src/commands/clipboard.rs");
    for command in TERMINAL_STREAM {
        let (commands, kind) = if command.starts_with("clipboard_") {
            (&clipboard, "async fn")
        } else {
            (&terminals, "fn")
        };
        let declared = format!("#[tauri::command]\npub {kind} {command}(");
        assert!(commands.contains(&declared), "not found: {declared}");
    }
}

/// Text typed just before the window closes is still waiting on a command
/// thread. It has to be written before the terminals close.
#[test]
fn a_shutdown_runs_the_waiting_commands_before_it_closes_the_terminals() {
    let shutdown = source("src/mcp/ai_session.rs");
    let flush = shutdown.find("lanes.flush(").expect("the flush is gone");
    let close = shutdown.find("tm.close_all(").expect("close_all is gone");
    assert!(flush < close);
}
