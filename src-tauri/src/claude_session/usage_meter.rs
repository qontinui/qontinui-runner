//! What one Claude CLI process has used so far, read from its `result` frames.
//!
//! A CLI process sends one `result` frame per turn, and its fields do not
//! cover the same span (Claude Agent SDK, "Track cost and usage", and the
//! recorded `2.1.358/two_turns.ndjson` fixture):
//!
//! - `total_cost_usd` and `modelUsage` are RUNNING TOTALS for the process,
//!   subagents included, plus any spend a resume restored;
//! - `usage` covers that turn's main loop only.
//!
//! So neither "sum the results" nor "take one result" is right. The meter
//! keeps the latest running total and starts a new segment when the totals
//! restart: `/clear` gives the next result a new `session_id`, and a total
//! that falls without one means the same thing.

use std::collections::BTreeMap;

use tracing::warn;

use crate::claude_protocol::types::{ModelUsage, ResultField, ResultMessage, UsageInfo};

/// Token usage and reported cost of a Claude CLI session.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct StreamJsonUsage {
    pub input: u64,
    pub output: u64,
    /// Prompt-cache write tokens (0 when the CLI reported none).
    pub cache_creation: u64,
    /// Prompt-cache read tokens (0 when the CLI reported none).
    pub cache_read: u64,
    /// What the CLI says the session cost. `None` is "not reported", never
    /// "free".
    pub total_cost_usd: Option<f64>,
}

impl StreamJsonUsage {
    fn add_tokens(&mut self, other: &StreamJsonUsage) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_creation = self.cache_creation.saturating_add(other.cache_creation);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
    }

    fn tokens(&self) -> u64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_creation)
            .saturating_add(self.cache_read)
    }

    fn from_turn(usage: &UsageInfo) -> Self {
        Self {
            input: usage.input_tokens.unwrap_or(0),
            output: usage.output_tokens.unwrap_or(0),
            cache_creation: usage.cache_creation_input_tokens.unwrap_or(0),
            cache_read: usage.cache_read_input_tokens.unwrap_or(0),
            total_cost_usd: None,
        }
    }

    fn from_model(usage: &ModelUsage) -> Self {
        Self {
            input: usage.input_tokens.unwrap_or(0),
            output: usage.output_tokens.unwrap_or(0),
            cache_creation: usage.cache_creation_input_tokens.unwrap_or(0),
            cache_read: usage.cache_read_input_tokens.unwrap_or(0),
            total_cost_usd: valid_cost(usage.cost_usd),
        }
    }
}

/// A process's totals, as [`SessionUsageMeter::totals`] answers them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SessionUsageTotals {
    pub usage: StreamJsonUsage,
    /// The model that did most of the work: the highest reported cost, then
    /// the most tokens. `None` when no result named a model.
    pub main_model: Option<String>,
}

/// The totals since the running counters last restarted.
#[derive(Debug, Default)]
struct Segment {
    /// The latest running cost. A zero is kept only until a nonzero arrives.
    cost: Option<f64>,
    /// The latest nonempty `modelUsage`.
    models: BTreeMap<String, StreamJsonUsage>,
    /// Sum of the per-turn `usage` objects; read only without `models`, so
    /// the two are never added together.
    turns: StreamJsonUsage,
}

impl Segment {
    fn tokens(&self) -> StreamJsonUsage {
        if self.models.is_empty() {
            return self.turns;
        }
        sum_models(&self.models)
    }
}

/// Reads every `result` frame of ONE CLI process. See the module docs.
#[derive(Debug, Default)]
pub struct SessionUsageMeter {
    session_id: Option<String>,
    closed: Vec<Segment>,
    current: Segment,
    /// Some result carried a usage object, a model total or a cost.
    observed: bool,
}

impl SessionUsageMeter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Take in one `result` frame.
    pub fn observe(&mut self, result: &ResultMessage) {
        let nested = match &result.result {
            Some(ResultField::Structured(content)) => Some(content),
            _ => None,
        };
        let cost = valid_cost(result.total_cost_usd.or_else(|| {
            nested
                .and_then(|c| c.extra.get("total_cost_usd"))
                .and_then(|v| v.as_f64())
        }));
        let turn = result
            .usage
            .as_ref()
            .or_else(|| nested.and_then(|c| c.usage.as_ref()));
        let models: BTreeMap<String, StreamJsonUsage> = result
            .model_usage
            .iter()
            .flatten()
            .map(|(name, usage)| (name.clone(), StreamJsonUsage::from_model(usage)))
            .collect();
        let model_tokens = sum_models(&models).tokens();

        // The session id first: `/clear` restarts the totals, and its first
        // result may report zero.
        let session_id = result.session_id.as_deref().filter(|s| !s.is_empty());
        let session_changed = matches!(
            (self.session_id.as_deref(), session_id),
            (Some(before), Some(now)) if before != now
        );
        // A zero after a nonzero total is a crashed turn's blank report, not a
        // restart: the last nonzero total stands.
        let cost_fell = matches!((self.current.cost, cost), (Some(before), Some(now)) if now > 0.0 && now < before);
        // A cost that rose is the better witness: the total did not restart.
        let cost_rose =
            matches!((self.current.cost, cost), (Some(before), Some(now)) if now > before);
        let tokens_fell = !cost_rose
            && model_tokens > 0
            && model_tokens < sum_models(&self.current.models).tokens();
        if session_changed || cost_fell || tokens_fell {
            if !session_changed {
                warn!(
                    session_id = session_id.unwrap_or("?"),
                    previous_cost_usd = ?self.current.cost,
                    reported_cost_usd = ?cost,
                    "the CLI's running usage total fell without a new session id; counting it as a restarted total"
                );
            }
            self.closed.push(std::mem::take(&mut self.current));
        }
        if let Some(id) = session_id {
            self.session_id = Some(id.to_string());
        }

        self.observed |= cost.is_some() || turn.is_some() || !models.is_empty();
        if let Some(now) = cost {
            if now > 0.0 || self.current.cost.is_none() {
                self.current.cost = Some(now);
            }
        }
        if model_tokens > 0 || self.current.models.is_empty() {
            self.current.models = models;
        }
        if let Some(turn) = turn {
            self.current
                .turns
                .add_tokens(&StreamJsonUsage::from_turn(turn));
        }
    }

    /// The process's totals so far; `None` until a result reports any usage.
    pub fn totals(&self) -> Option<SessionUsageTotals> {
        if !self.observed {
            return None;
        }
        let mut usage = StreamJsonUsage::default();
        let mut by_model: BTreeMap<&str, StreamJsonUsage> = BTreeMap::new();
        for segment in self.closed.iter().chain(std::iter::once(&self.current)) {
            usage.add_tokens(&segment.tokens());
            usage.total_cost_usd = add_cost(usage.total_cost_usd, segment.cost);
            for (name, model) in &segment.models {
                let entry = by_model.entry(name).or_default();
                entry.add_tokens(model);
                entry.total_cost_usd = add_cost(entry.total_cost_usd, model.total_cost_usd);
            }
        }
        let main_model = by_model
            .into_iter()
            .max_by(|(_, a), (_, b)| {
                let cost = |u: &StreamJsonUsage| u.total_cost_usd.unwrap_or(0.0);
                cost(a)
                    .total_cmp(&cost(b))
                    .then(a.tokens().cmp(&b.tokens()))
            })
            .map(|(name, _)| name.to_string());
        Some(SessionUsageTotals { usage, main_model })
    }
}

fn sum_models(models: &BTreeMap<String, StreamJsonUsage>) -> StreamJsonUsage {
    let mut sum = StreamJsonUsage::default();
    for model in models.values() {
        sum.add_tokens(model);
    }
    sum
}

fn add_cost(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        (a, b) => a.or(b),
    }
}

/// A reported cost that can be one: finite and not negative.
fn valid_cost(cost: Option<f64>) -> Option<f64> {
    cost.filter(|c| c.is_finite() && *c >= 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude_protocol::codec::decode_message;
    use crate::claude_protocol::types::ClaudeOutputMessage;

    /// Two user messages in one real `claude` 2.1.358 process.
    const TWO_TURNS: &str =
        include_str!("../../tests/fixtures/cli_protocol/claude/2.1.358/two_turns.ndjson");

    fn meter(lines: &[&str]) -> SessionUsageMeter {
        let mut meter = SessionUsageMeter::new();
        for line in lines {
            if let ClaudeOutputMessage::Result(r) = decode_message(line).expect("decodes") {
                meter.observe(&r);
            }
        }
        meter
    }

    fn totals(lines: &[&str]) -> SessionUsageTotals {
        meter(lines).totals().expect("usage was reported")
    }

    fn assert_cost(totals: &SessionUsageTotals, expected: f64) {
        let cost = totals.usage.total_cost_usd.expect("a cost was reported");
        assert!((cost - expected).abs() < 1e-9, "{cost} != {expected}");
    }

    fn turn(session: &str, cost: &str, input: u64, output: u64) -> String {
        format!(
            r#"{{"type":"result","subtype":"success","session_id":"{session}","total_cost_usd":{cost},"modelUsage":{{"m":{{"inputTokens":{input},"outputTokens":{output},"costUSD":{cost}}}}}}}"#
        )
    }

    #[test]
    fn a_recorded_second_turn_already_contains_the_first() {
        let t = totals(&TWO_TURNS.lines().collect::<Vec<_>>());
        // Result 1 reports 0.00154843, result 2 reports 0.00175261. Their sum
        // would be 0.00330104.
        assert_cost(&t, 0.00175261);
        assert_eq!(
            (
                t.usage.input,
                t.usage.output,
                t.usage.cache_creation,
                t.usage.cache_read
            ),
            (4, 12, 7184, 30941)
        );
        assert_eq!(t.main_model.as_deref(), Some("claude-haiku-5-5"));
    }

    #[test]
    fn clear_starts_a_new_total_that_is_added() {
        let t = totals(&[
            &turn("a", "0.50", 100, 10),
            &turn("a", "0.75", 150, 15),
            &turn("b", "0.10", 20, 2),
        ]);
        assert_cost(&t, 0.85);
        assert_eq!((t.usage.input, t.usage.output), (170, 17));
    }

    #[test]
    fn a_new_session_id_with_a_zero_total_still_closes_the_old_one() {
        let zero = r#"{"type":"result","session_id":"b","total_cost_usd":0,"usage":{"input_tokens":0,"output_tokens":0},"modelUsage":{}}"#;
        let t = totals(&[
            &turn("a", "0.75", 150, 15),
            zero,
            // Above "a"'s total, so only the id change separates the two.
            &turn("b", "0.80", 160, 16),
        ]);
        assert_cost(&t, 1.55);
        assert_eq!((t.usage.input, t.usage.output), (310, 31));
    }

    #[test]
    fn a_crashed_turns_zeroed_report_keeps_the_last_total() {
        let zeroed = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"a","total_cost_usd":0,"usage":{"input_tokens":0,"output_tokens":0},"modelUsage":{}}"#;
        let t = totals(&[&turn("a", "0.75", 150, 15), zeroed]);
        assert_cost(&t, 0.75);
        assert_eq!((t.usage.input, t.usage.output), (150, 15));
    }

    #[test]
    fn a_total_that_falls_under_one_session_id_is_a_restart() {
        let t = totals(&[&turn("a", "0.75", 150, 15), &turn("a", "0.10", 20, 2)]);
        assert_cost(&t, 0.85);
        assert_eq!((t.usage.input, t.usage.output), (170, 17));
    }

    #[test]
    fn fewer_tokens_with_a_higher_cost_is_not_a_restart() {
        let t = totals(&[&turn("a", "1.00", 150, 15), &turn("a", "1.20", 20, 2)]);
        assert_cost(&t, 1.20);
    }

    #[test]
    fn a_late_result_raises_the_total() {
        let t = totals(&[
            &turn("a", "0.50", 100, 10),
            &turn("a", "0.75", 150, 15),
            &turn("a", "0.90", 180, 18),
        ]);
        assert_cost(&t, 0.90);
        assert_eq!((t.usage.input, t.usage.output), (180, 18));
    }

    #[test]
    fn without_model_totals_the_turns_are_summed() {
        let line = |cost: &str, i: u64, models: &str| {
            format!(
                r#"{{"type":"result","session_id":"a","total_cost_usd":{cost},"usage":{{"input_tokens":{i},"output_tokens":3,"cache_read_input_tokens":7}}{models}}}"#
            )
        };
        // Absent on one turn, empty on the other: both mean "not reported".
        let t = totals(&[&line("0.1", 5, ""), &line("0.2", 6, r#","modelUsage":{}"#)]);
        assert_cost(&t, 0.2);
        assert_eq!(
            (t.usage.input, t.usage.output, t.usage.cache_read),
            (11, 6, 14)
        );
        assert_eq!(t.main_model, None);
    }

    #[test]
    fn an_unreported_cost_is_none_and_a_reported_zero_is_zero() {
        let t = totals(&[r#"{"type":"result","usage":{"input_tokens":120,"output_tokens":30}}"#]);
        assert_eq!(t.usage.total_cost_usd, None);
        let t = totals(&[
            r#"{"type":"result","total_cost_usd":0,"usage":{"input_tokens":1,"output_tokens":1}}"#,
        ]);
        assert_eq!(t.usage.total_cost_usd, Some(0.0));
        assert_eq!(meter(&[r#"{"type":"result"}"#]).totals(), None);
    }

    #[test]
    fn a_negative_cost_is_not_a_cost() {
        let t = totals(&[
            r#"{"type":"result","total_cost_usd":-1.0,"usage":{"input_tokens":1,"output_tokens":1}}"#,
        ]);
        assert_eq!(t.usage.total_cost_usd, None);
    }

    #[test]
    fn a_cost_without_token_counts_is_still_a_cost() {
        let t = totals(&[
            r#"{"type":"result","total_cost_usd":0.5,"usage":{"cache_read_input_tokens":9}}"#,
        ]);
        assert_cost(&t, 0.5);
        assert_eq!((t.usage.input, t.usage.cache_read), (0, 9));
    }

    #[test]
    fn nested_usage_and_cost_are_read() {
        let t = totals(&[
            r#"{"type":"result","result":{"usage":{"input_tokens":5,"output_tokens":6,"cache_read_input_tokens":7},"total_cost_usd":0.0002}}"#,
        ]);
        assert_cost(&t, 0.0002);
        assert_eq!(
            (t.usage.input, t.usage.output, t.usage.cache_read),
            (5, 6, 7)
        );
    }

    #[test]
    fn a_malformed_usage_field_does_not_lose_the_frame() {
        let t = totals(&[
            r#"{"type":"result","subtype":"success","total_cost_usd":0.5,"usage":"n/a","modelUsage":[1]}"#,
        ]);
        assert_cost(&t, 0.5);
        assert_eq!(t.usage.input, 0);
        assert_eq!(
            meter(&[r#"{"type":"result","total_cost_usd":"soon"}"#]).totals(),
            None
        );
    }

    #[test]
    fn the_main_model_is_the_one_that_cost_most() {
        let t = totals(&[
            r#"{"type":"result","total_cost_usd":0.6,"modelUsage":{"small":{"inputTokens":900,"outputTokens":90,"costUSD":0.1},"big":{"inputTokens":10,"outputTokens":5,"costUSD":0.5}}}"#,
        ]);
        assert_eq!(t.main_model.as_deref(), Some("big"));
        assert_eq!((t.usage.input, t.usage.output), (910, 95));
    }
}
