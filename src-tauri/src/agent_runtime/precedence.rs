//! coord's spawn precedence on the rows a pending-list pass pulls.
//!
//! Plan `2026-12-12-merge-train-sessions-take-precedence-over-other-spawns`
//! Phase 4 (D10). coord stamps an optional `precedence` block on each pulled
//! gate continuation, work-unit dispatch and agent launch, on the row or on its
//! payload:
//!
//! ```json
//! {"class": "merge" | "ordinary", "rank": 3, "reason": "..."}
//! ```
//!
//! A LOWER `rank` launches first. The block is absent when coord resolved
//! nothing, so a frame from an older coord parses exactly as before and its
//! rows keep today's order.
//!
//! Reading is lenient in every direction, because one row coord shapes
//! differently must never cost the rows beside it: an unknown key is ignored,
//! and a block that is not an object, or a `rank` that is not a non-negative
//! integer fitting a `u32`, reads as "no rank" rather than failing the row.

use serde::Deserialize;

/// coord's precedence for one pulled row. Every field is optional; only
/// [`Self::rank`] orders anything.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Precedence {
    /// `merge` or `ordinary` as coord sent it; carried for the pass's log
    /// line, never interpreted here.
    pub class: Option<String>,
    /// Lower launches first. `None`: the row follows every ranked row.
    pub rank: Option<u32>,
    /// coord's reason for the class, carried for the log line.
    pub reason: Option<String>,
}

/// Lenient reader for an optional `precedence` field (see the module doc).
pub(crate) fn deserialize_lenient_precedence<'de, D>(d: D) -> Result<Option<Precedence>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(d)?;
    Ok(precedence_from_value(&value))
}

/// The pure half of [`deserialize_lenient_precedence`].
fn precedence_from_value(value: &serde_json::Value) -> Option<Precedence> {
    let object = value.as_object()?;
    let text = |key: &str| object.get(key).and_then(|v| v.as_str()).map(str::to_string);
    Some(Precedence {
        class: text("class"),
        rank: object
            .get("rank")
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| u32::try_from(n).ok()),
        reason: text("reason"),
    })
}

/// The ONE block a row's precedence is read from: the row's own when it
/// carries a rank, else its payload's when that does, else whichever block is
/// present (row first). Rank and class are both read from this block, so a
/// row never launches on one block's rank while logging another's class.
fn effective_block<'a>(
    row: Option<&'a Precedence>,
    payload: Option<&'a Precedence>,
) -> Option<&'a Precedence> {
    let ranked = |p: &&Precedence| p.rank.is_some();
    row.filter(ranked)
        .or_else(|| payload.filter(ranked))
        .or(row)
        .or(payload)
}

/// The rank a row launches in, from [`effective_block`].
pub(super) fn effective_rank(
    row: Option<&Precedence>,
    payload: Option<&Precedence>,
) -> Option<u32> {
    effective_block(row, payload).and_then(|p| p.rank)
}

/// The class shown beside a rank in the pass's log line, from the same block
/// [`effective_rank`] read.
pub(super) fn effective_class<'a>(
    row: Option<&'a Precedence>,
    payload: Option<&'a Precedence>,
) -> Option<&'a str> {
    effective_block(row, payload).and_then(|p| p.class.as_deref())
}

/// Order `rows` (given in today's order) by `rank`: ranked rows first, lower
/// rank first; rows without a rank after them. STABLE, so rows of equal rank,
/// and every unranked row, keep the order they came in. With no rank anywhere
/// (an older coord) the result is the input, unchanged.
pub(super) fn merge_by_rank<T>(mut rows: Vec<T>, rank: impl Fn(&T) -> Option<u32>) -> Vec<T> {
    // `sort_by_key` is a stable sort.
    rows.sort_by_key(|row| match rank(row) {
        Some(n) => (false, n),
        None => (true, 0),
    });
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: serde_json::Value) -> Option<Precedence> {
        #[derive(Deserialize)]
        struct Holder {
            #[serde(default, deserialize_with = "deserialize_lenient_precedence")]
            precedence: Option<Precedence>,
        }
        serde_json::from_value::<Holder>(json)
            .expect("a precedence block never fails its row")
            .precedence
    }

    /// The wire contract: class / rank / reason, unknown keys ignored.
    #[test]
    fn the_wire_block_parses_and_tolerates_unknown_keys() {
        assert_eq!(
            parse(serde_json::json!({"precedence": {
                "class": "merge", "rank": 2, "reason": "train head", "tier": 1, "basis": {}
            }})),
            Some(Precedence {
                class: Some("merge".into()),
                rank: Some(2),
                reason: Some("train head".into()),
            })
        );
    }

    /// An older coord sends no block; a malformed one reads as no rank and
    /// never fails the row.
    #[test]
    fn an_absent_or_malformed_block_reads_as_no_rank() {
        assert_eq!(parse(serde_json::json!({})), None);
        assert_eq!(parse(serde_json::json!({"precedence": null})), None);
        assert_eq!(parse(serde_json::json!({"precedence": "merge"})), None);
        for rank in [
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("3"),
            serde_json::json!(u64::from(u32::MAX) + 1),
        ] {
            let p = parse(serde_json::json!({"precedence": {"class": "merge", "rank": rank}}))
                .expect("an object is a block");
            assert_eq!(p.rank, None, "rank {rank} is not a u32");
            assert_eq!(p.class.as_deref(), Some("merge"));
        }
    }

    /// The row's rank wins over its payload's; either alone is taken.
    #[test]
    fn the_row_rank_wins_over_the_payload_rank() {
        let r = |n| Precedence {
            rank: Some(n),
            ..Default::default()
        };
        assert_eq!(effective_rank(Some(&r(1)), Some(&r(9))), Some(1));
        assert_eq!(effective_rank(None, Some(&r(9))), Some(9));
        assert_eq!(
            effective_rank(Some(&Precedence::default()), Some(&r(9))),
            Some(9)
        );
        assert_eq!(effective_rank(None, None), None);
    }

    /// Class comes from the block the rank came from: a row block carrying a
    /// class but no rank does not lend its class to the payload's rank.
    ///
    /// Mutant killed: pick the class independently of the rank.
    #[test]
    fn rank_and_class_come_from_one_block() {
        let block = |class: &str, rank: Option<u32>| Precedence {
            class: Some(class.to_string()),
            rank,
            reason: None,
        };
        let row = block("ordinary", None);
        let payload = block("merge", Some(0));
        assert_eq!(effective_rank(Some(&row), Some(&payload)), Some(0));
        assert_eq!(effective_class(Some(&row), Some(&payload)), Some("merge"));
        let ranked_row = block("ordinary", Some(5));
        assert_eq!(effective_rank(Some(&ranked_row), Some(&payload)), Some(5));
        assert_eq!(
            effective_class(Some(&ranked_row), Some(&payload)),
            Some("ordinary")
        );
        // No rank anywhere: the row's class is still shown.
        let unranked = block("merge", None);
        assert_eq!(
            effective_class(Some(&row), Some(&unranked)),
            Some("ordinary")
        );
        assert_eq!(effective_class(None, Some(&unranked)), Some("merge"));
    }

    /// Ranked first in rank order, ties and unranked rows in arrival order.
    ///
    /// Mutants killed: an unstable sort (ties reorder), unranked first, rank
    /// descending.
    #[test]
    fn merge_is_stable_and_puts_unranked_rows_last() {
        let rows = vec![
            ("a", None),
            ("b", Some(5)),
            ("c", Some(1)),
            ("d", None),
            ("e", Some(5)),
            ("f", Some(1)),
        ];
        let merged: Vec<&str> = merge_by_rank(rows, |r| r.1)
            .into_iter()
            .map(|r| r.0)
            .collect();
        assert_eq!(merged, ["c", "f", "b", "e", "a", "d"]);
    }

    /// No rank anywhere (an older coord): the order is untouched.
    #[test]
    fn no_rank_anywhere_keeps_the_order() {
        let rows: Vec<(u32, Option<u32>)> = (0..10).map(|i| (i, None)).collect();
        let merged: Vec<u32> = merge_by_rank(rows, |r| r.1)
            .into_iter()
            .map(|r| r.0)
            .collect();
        assert_eq!(merged, (0..10).collect::<Vec<_>>());
    }
}
