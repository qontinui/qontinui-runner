//! Which finish of a session stands: the runner's own mark, or what coord's row
//! says.
//!
//! A session can report through either of them. A report that went through the
//! runner is in both; one that went to coord directly is only there, and so is a
//! later report that the session works again. The later of the two counts.

use session_lifecycle::closing::{Ms, Read, CLOCK_BAND};

/// The runner's own mark on the session record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    pub at: Ms,
    /// Coord has confirmed it.
    pub synced: bool,
}

/// What coord's row of the session reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Finished,
    WaitingHuman,
    /// `working`, `blocked`, or nothing at all.
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row {
    pub status: Status,
    /// Since when. For a finish the runner delivered this is the time of the
    /// runner's own mark.
    pub since: Option<Ms>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Said {
    pub mark: Option<Mark>,
    /// `Known(None)`: coord has no row for this session.
    pub coord: Read<Option<Row>>,
    /// When the closer last took a finish of this session back.
    pub taken_back: Option<Ms>,
    pub now: Ms,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// The runner's mark.
    Mark(Ms),
    /// A finish only coord has, or a later one than the runner's. The runner
    /// takes it over.
    FromCoord(Ms),
    /// The session itself reported something else after the runner's mark, so
    /// the mark goes. Coord knows already.
    Superseded(Ms),
    /// It was taken back at this time and no new one came.
    TakenBack(Ms),
    /// The session is at work, or waits for the operator.
    None,
}

pub fn standing(said: &Said) -> Standing {
    let row = match said.coord {
        Read::Known(row) => row,
        Read::Unread => None,
    };
    let later_than = |at: Ms, since: Option<Ms>| since.filter(|since| *since > at + CLOCK_BAND);
    match (said.mark, row) {
        (Some(mark), Some(row)) => match (row.status, later_than(mark.at, row.since)) {
            (Status::Finished, Some(since)) => Standing::FromCoord(since),
            // Until coord has confirmed the mark, its row is simply older news.
            (Status::WaitingHuman | Status::Other, Some(since)) if mark.synced => {
                Standing::Superseded(since)
            }
            _ => Standing::Mark(mark.at),
        },
        (Some(mark), None) => Standing::Mark(mark.at),
        (None, Some(Row { status, since })) if status == Status::Finished => {
            let at = since.unwrap_or(said.now);
            match said.taken_back {
                // Coord has not heard yet that this one was taken back.
                Some(back) if since.is_none() || back >= at => Standing::TakenBack(back),
                _ => Standing::FromCoord(at),
            }
        }
        (None, Some(row)) if row.status == Status::WaitingHuman => Standing::None,
        (None, _) => said.taken_back.map_or(Standing::None, Standing::TakenBack),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Ms = 1_800_000_000_000;
    const AT: Ms = NOW - 3_600_000;
    const LATER: Ms = AT + 60_000;

    fn said(mark: Option<Mark>, coord: Read<Option<Row>>, taken_back: Option<Ms>) -> Standing {
        standing(&Said {
            mark,
            coord,
            taken_back,
            now: NOW,
        })
    }

    fn row(status: Status, since: impl Into<Option<Ms>>) -> Read<Option<Row>> {
        Read::Known(Some(Row {
            status,
            since: since.into(),
        }))
    }

    const SYNCED: Option<Mark> = Some(Mark {
        at: AT,
        synced: true,
    });
    const UNSYNCED: Option<Mark> = Some(Mark {
        at: AT,
        synced: false,
    });

    #[test]
    fn the_mark_stands_while_coord_says_nothing_newer() {
        for coord in [
            Read::Unread,
            Read::Known(None),
            row(Status::Finished, AT),
            row(Status::Finished, AT + CLOCK_BAND),
            row(Status::Finished, None),
            // Coord lost it: healing that is not the closer's business.
            row(Status::Other, AT - 1),
            row(Status::Other, None),
        ] {
            assert_eq!(said(SYNCED, coord, None), Standing::Mark(AT), "{coord:?}");
        }
    }

    #[test]
    fn a_later_report_of_the_session_counts_whatever_it_says() {
        assert_eq!(
            said(SYNCED, row(Status::Finished, LATER), None),
            Standing::FromCoord(LATER)
        );
        for status in [Status::Other, Status::WaitingHuman] {
            assert_eq!(
                said(SYNCED, row(status, LATER), None),
                Standing::Superseded(LATER)
            );
        }
    }

    #[test]
    fn a_mark_on_its_way_to_coord_is_not_overtaken_by_the_row_it_will_change() {
        assert_eq!(
            said(UNSYNCED, row(Status::Other, LATER), None),
            Standing::Mark(AT)
        );
    }

    #[test]
    fn a_finish_that_only_coord_has_is_taken_over() {
        assert_eq!(
            said(None, row(Status::Finished, AT), None),
            Standing::FromCoord(AT)
        );
        assert_eq!(
            said(None, row(Status::Finished, None), None),
            Standing::FromCoord(NOW)
        );
        // Also after an earlier one was taken back.
        assert_eq!(
            said(None, row(Status::Finished, LATER), Some(AT)),
            Standing::FromCoord(LATER)
        );
    }

    #[test]
    fn a_finish_taken_back_stays_so_until_a_new_one_comes() {
        for coord in [
            Read::Unread,
            Read::Known(None),
            row(Status::Other, LATER),
            row(Status::Finished, AT),
            row(Status::Finished, LATER),
            row(Status::Finished, None),
        ] {
            assert_eq!(
                said(None, coord, Some(LATER)),
                Standing::TakenBack(LATER),
                "{coord:?}"
            );
        }
        // It waits for the operator now: not held, and not on the list.
        assert_eq!(
            said(None, row(Status::WaitingHuman, LATER), Some(LATER)),
            Standing::None
        );
    }

    #[test]
    fn a_session_that_never_finished_is_none_of_the_closers_business() {
        for coord in [
            Read::Unread,
            Read::Known(None),
            row(Status::Other, AT),
            row(Status::WaitingHuman, AT),
        ] {
            assert_eq!(said(None, coord, None), Standing::None);
        }
    }
}
