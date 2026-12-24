//! Which wake-up or repeating job of a session is still ahead (row 5).
//!
//! The runner hands in what the transcript shows, in its order; the times come
//! from the tools' own results, never from the delay that was asked for: Claude
//! Code moves a wake-up to a whole minute and limits it.
//!
//! Claude Code can also wake a `/loop` turn that armed nothing, once, twenty
//! minutes later. It leaves no record, and it asks whether the loop goes on; a
//! session that has just reported finished has answered that.

use super::{Ms, AFTER_A_WAKE_UP};

/// One record of the transcript that arms or disarms something.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seen {
    /// A wake-up was set. A session has one at most: the next replaces it.
    WakeUp {
        at: Ms,
        due: Ms,
    },
    /// The wake-up was cancelled.
    NoWakeUp,
    /// A job was created. `due` is the time of one that runs once.
    Job {
        at: Ms,
        id: String,
        repeating: bool,
        /// Written to disk, so it outlives the process that armed it.
        durable: bool,
        due: Option<Ms>,
    },
    JobGone {
        id: String,
    },
    /// A later process took the armed jobs over.
    TakenOver,
}

/// What is ahead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Ahead {
    /// The latest single wake-up still to come.
    pub wake_up: Option<Ms>,
    pub repeating: bool,
}

impl Ahead {
    /// A wake-up counts until ten minutes after its time: by then it has opened
    /// a turn, which takes the finish back, or it was lost.
    pub fn wakes(&self, now: Ms) -> bool {
        self.wake_up.is_some_and(|due| now < due + AFTER_A_WAKE_UP)
    }
}

/// What the records leave armed. `process_started` is when the `claude` that
/// runs now began: what an earlier one armed died with it, unless it was durable
/// or taken over. `None`, when that is not known, keeps everything.
pub fn ahead(seen: &[Seen], process_started: Option<Ms>) -> Ahead {
    struct Job<'a> {
        id: &'a str,
        repeating: bool,
        due: Option<Ms>,
    }
    let alive = |armed: Ms, index: usize| {
        process_started.is_none_or(|start| armed >= start)
            || seen.iter().skip(index).any(|s| *s == Seen::TakenOver)
    };
    let mut wake_up: Option<Ms> = None;
    let mut jobs: Vec<Job<'_>> = Vec::new();
    for (index, record) in seen.iter().enumerate() {
        match record {
            Seen::WakeUp { at, due } => wake_up = alive(*at, index).then_some(*due),
            Seen::NoWakeUp => wake_up = None,
            Seen::Job {
                at,
                id,
                repeating,
                durable,
                due,
            } => {
                jobs.retain(|j| j.id != id);
                if *durable || alive(*at, index) {
                    jobs.push(Job {
                        id,
                        repeating: *repeating,
                        due: *due,
                    });
                }
            }
            Seen::JobGone { id } => jobs.retain(|j| j.id != id),
            Seen::TakenOver => {}
        }
    }
    Ahead {
        wake_up: jobs
            .iter()
            .filter(|j| !j.repeating)
            .filter_map(|j| j.due)
            .chain(wake_up)
            .max(),
        // One that runs once at a time nobody could read is treated like a
        // repeating one: it does not end by itself as far as anyone can tell.
        repeating: jobs.iter().any(|j| j.repeating || j.due.is_none()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::closing::MINUTE;

    fn job(at: Ms, id: &str, repeating: bool, durable: bool, due: Option<Ms>) -> Seen {
        Seen::Job {
            at,
            id: id.into(),
            repeating,
            durable,
            due,
        }
    }

    #[test]
    fn the_last_wake_up_counts_until_ten_minutes_after_its_time() {
        let seen = [
            Seen::WakeUp { at: 0, due: 50 },
            Seen::WakeUp {
                at: 10,
                due: 20 * MINUTE,
            },
        ];
        let ahead = ahead(&seen, None);
        assert_eq!(ahead.wake_up, Some(20 * MINUTE));
        assert!(ahead.wakes(30 * MINUTE - 1));
        assert!(!ahead.wakes(30 * MINUTE));
    }

    #[test]
    fn a_cancelled_wake_up_is_gone() {
        let seen = [Seen::WakeUp { at: 0, due: 50 }, Seen::NoWakeUp];
        assert_eq!(ahead(&seen, None), Ahead::default());
    }

    #[test]
    fn a_repeating_job_stays_until_it_is_deleted() {
        let mut seen = vec![job(0, "a", true, false, None)];
        assert!(ahead(&seen, None).repeating);
        seen.push(Seen::JobGone { id: "a".into() });
        assert!(!ahead(&seen, None).repeating);
    }

    #[test]
    fn a_job_that_runs_once_is_a_wake_up() {
        let seen = [job(0, "a", false, false, Some(70))];
        assert_eq!(
            ahead(&seen, None),
            Ahead {
                wake_up: Some(70),
                repeating: false
            }
        );
        // Its time could not be read: nobody can tell when it ends.
        assert!(ahead(&[job(0, "a", false, false, None)], None).repeating);
    }

    #[test]
    fn what_an_earlier_process_armed_is_gone_unless_kept() {
        let armed = [
            Seen::WakeUp { at: 5, due: 900 },
            job(5, "loop", true, false, None),
        ];
        assert_eq!(ahead(&armed, Some(100)), Ahead::default());
        assert!(ahead(&armed, Some(5)).repeating);

        let mut taken_over = armed.to_vec();
        taken_over.push(Seen::TakenOver);
        assert!(ahead(&taken_over, Some(100)).repeating);
        assert_eq!(ahead(&taken_over, Some(100)).wake_up, Some(900));

        let durable = [job(5, "loop", true, true, None)];
        assert!(ahead(&durable, Some(100)).repeating);
    }
}
