//! Monitor listings in the order the library numbers monitors.
//!
//! A monitor index is chosen from a runner listing and read by the qontinui
//! library, which numbers monitors as `mss` lists them. Windows and macOS give
//! Tauri and `mss` the same system call. Linux does not: `mss` asks X for the
//! RandR monitors on each query (the server puts the primary first), while
//! GDK, behind Tauri, keeps the order it first saw and appends what changes.
//! After a monitor is re-plugged or the primary is changed, the two differ.

use std::collections::HashMap;

/// `monitors` in the library's order, matched by monitor name.
pub fn in_library_order(monitors: Vec<tauri::Monitor>) -> Vec<tauri::Monitor> {
    match library_monitor_names() {
        Some(names) => order_by_names(monitors, |m| m.name().map(String::as_str), &names),
        None => monitors,
    }
}

/// Sort `monitors` as `names` lists them. Unless the names pair off one to
/// one (a Wayland session names monitors differently), the order is kept.
fn order_by_names<T>(
    mut monitors: Vec<T>,
    name_of: impl Fn(&T) -> Option<&str>,
    names: &[String],
) -> Vec<T> {
    let rank: HashMap<&str, usize> = names
        .iter()
        .enumerate()
        .map(|(index, name)| (name.as_str(), index))
        .collect();
    let mut ranks: Vec<Option<usize>> = monitors
        .iter()
        .map(|m| name_of(m).and_then(|name| rank.get(name).copied()))
        .collect();
    ranks.sort_unstable();
    if ranks.into_iter().eq((0..names.len()).map(Some)) {
        monitors.sort_by_key(|m| name_of(m).and_then(|name| rank.get(name).copied()));
    } else {
        tracing::debug!(?names, "monitor names do not match; listing order kept");
    }
    monitors
}

/// The names of the active RandR monitors, in the order `mss` lists them.
/// `None` without an X display or RandR 1.5.
#[cfg(target_os = "linux")]
fn library_monitor_names() -> Option<Vec<String>> {
    use x11rb::connection::Connection;
    use x11rb::protocol::randr::ConnectionExt as _;
    use x11rb::protocol::xproto::ConnectionExt as _;

    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots.get(screen)?.root;
    conn.randr_query_version(1, 5).ok()?.reply().ok()?;
    let reply = conn.randr_get_monitors(root, true).ok()?.reply().ok()?;
    reply
        .monitors
        .iter()
        .map(|monitor| {
            let atom = conn.get_atom_name(monitor.name).ok()?.reply().ok()?;
            String::from_utf8(atom.name).ok()
        })
        .collect()
}

#[cfg(not(target_os = "linux"))]
fn library_monitor_names() -> Option<Vec<String>> {
    None
}

#[cfg(test)]
mod tests {
    use super::order_by_names;

    fn ordered(listed: &[&'static str], library: &[&str]) -> Vec<&'static str> {
        let library: Vec<String> = library.iter().map(|name| name.to_string()).collect();
        order_by_names(listed.to_vec(), |name| Some(*name), &library)
    }

    #[test]
    fn a_reordered_listing_follows_the_library() {
        assert_eq!(
            ordered(&["HDMI-1", "DP-2", "DP-1"], &["DP-1", "HDMI-1", "DP-2"]),
            ["DP-1", "HDMI-1", "DP-2"]
        );
    }

    #[test]
    fn names_that_do_not_pair_off_keep_the_listed_order() {
        let listed = ["DELL U2720Q", "LG HDR 4K"];
        assert_eq!(ordered(&listed, &["XWAYLAND1", "XWAYLAND0"]), listed);
        // Sorting by rank alone would move the unknown DP-2 to the front.
        assert_eq!(ordered(&["DP-1", "DP-2"], &["DP-1"]), ["DP-1", "DP-2"]);
        assert_eq!(ordered(&["DP-2"], &["DP-1", "DP-2"]), ["DP-2"]);
        assert_eq!(
            ordered(&["DP-2", "DP-2"], &["DP-1", "DP-2"]),
            ["DP-2", "DP-2"]
        );
    }

    /// Both listings whose index reaches the library must be reordered.
    #[test]
    fn the_monitor_listings_use_the_library_order() {
        for (file, source) in [
            ("mcp/monitors.rs", include_str!("../mcp/monitors.rs")),
            (
                "commands/execution/executor_status.rs",
                include_str!("../commands/execution/executor_status.rs"),
            ),
        ] {
            assert!(
                source.contains("let monitors = in_library_order(monitors);"),
                "{file} lists monitors in Tauri's order"
            );
        }
    }
}
