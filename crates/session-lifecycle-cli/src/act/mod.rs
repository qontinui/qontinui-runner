//! The interim host's actuators: everything here writes to a pane, a session
//! or coord: the registry-gated paste ([`paste`]), the T43 residue clear
//! ([`residue`]) and the remedies ([`remedy`]), with their journal
//! ([`journal`]) and the seams they act through ([`doors`]). Every one of them
//! lives under this module so the backstop covers them.
//!
//! **None of them ends a session.** Whether a finished tab closes is the
//! runner's to decide (`session_lifecycle::closing::decide`) and its to do; the
//! test below holds this crate to that.
//!
//! **Architecture §9.5's dated backstop.** The interim actuators exist only
//! until build X ships. [`backstop::verdict`] fails from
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
pub mod journal;
pub mod pane_lock;
pub mod paste;
pub mod remedy;
pub mod residue;

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    /// The doors of one tab this crate may call. A tab ends through others:
    /// `DELETE /terminals/{id}` and `POST /terminals/{id}/graceful-exit`.
    const TAB_DOORS: [&str; 3] = ["/buffer", "/submit-prompt", "/write"];

    fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).expect("src is readable") {
            let p = e.expect("entry").path();
            if p.is_dir() {
                sources(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }

    /// Every path under `/terminals/{id}` that `code` names, comments left out.
    fn tab_paths(code: &str) -> Vec<String> {
        code.lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .flat_map(|l| l.split("/terminals/{").skip(1))
            .map(|rest| {
                let after = rest.split_once('}').map_or("", |(_, a)| a);
                after
                    .chars()
                    .take_while(|c| *c == '/' || *c == '-' || c.is_ascii_alphanumeric())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn this_crate_calls_no_door_that_ends_a_tab() {
        let mut files = Vec::new();
        sources(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut files,
        );
        let mut seen = Vec::new();
        for f in files.iter().filter(|f| !f.ends_with("act/mod.rs")) {
            let text = std::fs::read_to_string(f).expect("readable");
            for path in tab_paths(&text) {
                assert!(
                    TAB_DOORS.contains(&path.as_str()),
                    "{} calls `/terminals/{{id}}{path}`",
                    f.display()
                );
                seen.push(path);
            }
        }
        seen.sort();
        seen.dedup();
        assert_eq!(seen, TAB_DOORS, "the scan reads the calls it judges");
        // The scan sees both ways a tab ends.
        assert_eq!(
            tab_paths("let url = format!(\"{}/terminals/{id}\", self.base);"),
            [""]
        );
        assert_eq!(
            tab_paths("&format!(\"/terminals/{id}/graceful-exit\"),"),
            ["/graceful-exit"]
        );
    }
}
