//! Which sessions their users keep from the product: the button "Hands off" on a
//! session's window (plan
//! `2026-12-25-per-session-overlord-exemption-and-device-wake-budget`).
//!
//! This build has no such button, so nobody is exempt. Once it has one, the
//! stored answer is read here and nowhere else in the closer. The tests below
//! fail until that is done.

use session_lifecycle::closing::Read;

use super::Here;

/// Read once for all that is looked at together.
pub(super) struct Exemptions;

impl Exemptions {
    pub async fn read(_here: &Here) -> Self {
        Exemptions
    }

    /// Does its user keep this session?
    pub fn of(&self, _claude_session_id: &str) -> Read<bool> {
        Read::Known(false)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// A source file without its tests. Empty when there is no such file.
    fn source(path: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join(path);
        let text = std::fs::read_to_string(path).unwrap_or_default();
        text.split("#[cfg(test)]").next().unwrap().to_string()
    }

    /// The button and the closer were built side by side. Without this the one
    /// that lands second could leave them apart, and the closer would close the
    /// very sessions their users told the product to leave alone.
    #[test]
    fn a_stored_exemption_is_read_by_the_closer() {
        let is_stored = source("session/session_org_store.rs").contains("fn read_exemptions(");
        let is_read = source("session/closing/exempt.rs").contains("read_exemptions(");
        assert_eq!(is_read, is_stored);
    }

    /// The same for the number of turns the product may start on a computer.
    #[test]
    fn telling_a_session_draws_from_the_budget_of_the_computer() {
        let has_budget = source("wake_budget.rs").contains("async fn draw(");
        let draws = source("session/closing/remind.rs").contains("wake_budget::draw(");
        assert_eq!(draws, has_budget);
    }
}
