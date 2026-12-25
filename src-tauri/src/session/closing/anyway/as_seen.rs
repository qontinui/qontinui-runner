//! What a person saw in the list of finished sessions when they ordered the end
//! of one, compared with what is in the tab when the order comes. Another session
//! may run there by then, or the same one may be at work again.

use std::collections::HashMap;

use session_lifecycle::closing::{decide, Ms, Step};

use super::Refusal;
use crate::session::closing::facts::Round;
use crate::session::closing::memory::Kept;
use crate::session::closing::tabs::Tab;
use crate::session::closing::{state, Here};
use crate::session::session_lifecycle_store::TerminalSessionRecord;

/// Both as the list gave them. An order from elsewhere may name neither, and then
/// it means whatever is in the tab.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AsSeen {
    pub claude_session_id: Option<String>,
    pub finished_at: Option<Ms>,
}

impl AsSeen {
    /// Is it still so? An error is why the order is not carried out.
    pub(super) async fn still(&self, here: &Here, tab: Option<&Tab>) -> Result<(), Refusal> {
        let kept = tab.and_then(|tab| {
            let id = tab.claude_session_id();
            state::with(|s| s.memory.sessions.get(id).cloned())
        });
        if self.differs(tab.map(|tab| &tab.record), kept.as_ref()) {
            return Err(Refusal::SessionChanged);
        }
        let Some(tab) = tab.filter(|_| self.finished_at.is_some()) else {
            return Ok(());
        };
        let kept = kept.unwrap_or_else(|| Kept {
            finish: tab.record.finished_at,
            ..Kept::default()
        });
        let of_it = std::slice::from_ref(tab);
        let round = Round::take(here, of_it, HashMap::new(), false, false).await;
        let round = round.ok_or(Refusal::Starting)?;
        let look = round.look(tab, &kept, None).await;
        // One that is at work again is on no list. What cannot be read says
        // nothing of the kind.
        match look.map(|look| decide(&look.facts, &kept.holds()).step) {
            Some(Step::NotFinished) => Err(Refusal::SessionChanged),
            _ => Ok(()),
        }
    }

    /// Does the tab belong to another session now, or stands another finish on it?
    fn differs(&self, record: Option<&TerminalSessionRecord>, kept: Option<&Kept>) -> bool {
        let now = record.map(|record| record.claude_session_id.as_str());
        let seen = self.claude_session_id.as_deref();
        if seen.is_some_and(|seen| now != Some(seen)) {
            return true;
        }
        // The list shows since when a finish has been taken back where none stands.
        let finished = record.and_then(|record| record.finished_at);
        let finished = finished.or(kept.and_then(|kept| kept.taken_back));
        self.finished_at.is_some_and(|seen| finished != Some(seen))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::session_lifecycle_store::test_open_record;

    fn seen(id: Option<&str>, finished_at: Option<Ms>) -> AsSeen {
        AsSeen {
            claude_session_id: id.map(str::to_string),
            finished_at,
        }
    }

    #[test]
    fn an_order_means_the_session_and_the_finish_that_were_seen() {
        let record = |finished_at| TerminalSessionRecord {
            finished_at,
            ..test_open_record("s")
        };
        let taken_back = Kept {
            taken_back: Some(9),
            ..Kept::default()
        };
        let finished = record(Some(5));
        let differs = |seen: AsSeen, record, kept| seen.differs(record, kept);
        for same in [
            seen(Some("s"), Some(5)),
            seen(Some("s"), None),
            seen(None, Some(5)),
        ] {
            assert!(!differs(same, Some(&finished), None));
        }
        for other in [
            seen(Some("t"), Some(5)),
            seen(Some("s"), Some(4)),
            seen(None, Some(9)),
        ] {
            assert!(differs(other, Some(&finished), Some(&taken_back)));
        }
        // Its finish was taken back: the one that was seen, or before that.
        let working = record(None);
        assert!(differs(
            seen(None, Some(5)),
            Some(&working),
            Some(&taken_back)
        ));
        assert!(!differs(
            seen(None, Some(9)),
            Some(&working),
            Some(&taken_back)
        ));
        assert!(differs(seen(None, Some(5)), Some(&working), None));
        // The tab belongs to no session any more.
        assert!(differs(seen(Some("s"), None), None, None));
        assert!(differs(seen(None, Some(5)), None, None));
        assert!(!differs(AsSeen::default(), None, None));
    }
}
