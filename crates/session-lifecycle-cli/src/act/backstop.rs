//! The dated backstop on the interim actuators (architecture §9.5; lifecycle
//! plan Phase 40 step "a runner CI lint that fails after 2027-01-31 while the
//! CLI's actuator code exists"; Phase 138 deletes `act/`).

/// 2027-02-01T00:00:00Z as Unix seconds: the first instant the interim
/// actuators are past their date.
pub const BACKSTOP_UNIX: i64 = 1_801_440_000;

/// `Ok` before the backstop, `Err` naming the remedy from it on.
pub fn verdict(now_unix: i64) -> Result<(), String> {
    if now_unix >= BACKSTOP_UNIX {
        Err(format!(
            "the interim lifecycle actuators (crates/session-lifecycle-cli/src/act/) are past \
             their dated backstop 2027-02-01T00:00:00Z (now {now_unix}): delete act/ (lifecycle \
             plan Phase 138); do not move the date"
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_second_before_the_backstop_passes() {
        assert_eq!(verdict(1_801_439_999), Ok(()));
    }

    #[test]
    fn the_backstop_instant_fails() {
        assert!(verdict(1_801_440_000).is_err());
    }

    /// Reads the real clock: from 2027-02-01T00:00Z this test is red for as
    /// long as `act/` exists. An unreadable clock fails it too.
    #[test]
    fn interim_actuators_past_backstop() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("the system clock reads after 1970");
        let now = i64::try_from(now.as_secs()).expect("seconds fit i64");
        if let Err(e) = verdict(now) {
            panic!("{e}");
        }
    }
}
