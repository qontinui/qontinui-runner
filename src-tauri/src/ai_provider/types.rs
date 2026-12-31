#![allow(dead_code)]

/// Result of running an AI prompt
#[derive(Debug, Clone)]
pub struct AiResponse {
    pub success: bool,
    pub output: String,
    pub error: Option<String>,
    /// Input tokens consumed (available for API providers only)
    pub input_tokens: Option<u64>,
    /// Output tokens generated (available for API providers only)
    pub output_tokens: Option<u64>,
    /// Tokens written to Anthropic prompt cache (1.25x base input price)
    pub cache_creation_tokens: Option<u64>,
    /// Tokens read from Anthropic prompt cache (0.1x base input price)
    pub cache_read_tokens: Option<u64>,
    /// What the provider itself says the call cost, in USD.
    pub reported_cost_usd: Option<f64>,
    /// The model the provider says ran.
    pub main_model: Option<String>,
    /// The usage may cover several model calls: a CLI process, or a call that
    /// was retried.
    pub several_calls: bool,
}

impl AiResponse {
    /// Create a successful response with token information
    pub fn success_with_tokens(output: String, input_tokens: u64, output_tokens: u64) -> Self {
        Self {
            success: true,
            output,
            error: None,
            input_tokens: Some(input_tokens),
            output_tokens: Some(output_tokens),
            cache_creation_tokens: None,
            cache_read_tokens: None,
            reported_cost_usd: None,
            main_model: None,
            several_calls: false,
        }
    }

    /// Create a successful response with token and cache information
    pub fn success_with_cache_tokens(
        output: String,
        input_tokens: u64,
        output_tokens: u64,
        cache_creation_tokens: u64,
        cache_read_tokens: u64,
    ) -> Self {
        Self {
            success: true,
            output,
            error: None,
            input_tokens: Some(input_tokens),
            output_tokens: Some(output_tokens),
            cache_creation_tokens: if cache_creation_tokens > 0 {
                Some(cache_creation_tokens)
            } else {
                None
            },
            cache_read_tokens: if cache_read_tokens > 0 {
                Some(cache_read_tokens)
            } else {
                None
            },
            reported_cost_usd: None,
            main_model: None,
            several_calls: false,
        }
    }

    /// Create a successful response without token information (for CLI providers)
    pub fn success(output: String) -> Self {
        Self {
            success: true,
            output,
            error: None,
            input_tokens: None,
            output_tokens: None,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            reported_cost_usd: None,
            main_model: None,
            several_calls: false,
        }
    }

    /// Create an error response
    pub fn error(message: String) -> Self {
        Self {
            success: false,
            output: String::new(),
            error: Some(message),
            input_tokens: None,
            output_tokens: None,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            reported_cost_usd: None,
            main_model: None,
            several_calls: false,
        }
    }

    /// Create an error response with partial output
    pub fn error_with_output(output: String, message: String) -> Self {
        Self {
            success: false,
            output,
            error: Some(message),
            input_tokens: None,
            output_tokens: None,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            reported_cost_usd: None,
            main_model: None,
            several_calls: false,
        }
    }

    /// Record `model` as the one that ran, unless the provider named it itself.
    pub(super) fn ran_model(mut self, model: Option<&str>) -> Self {
        if self.main_model.is_none() && self.total_tokens().is_some() {
            self.main_model = model.map(str::to_string);
        }
        self
    }

    /// Add what `earlier` attempts at the same request used and cost, so the
    /// answer that is returned accounts for all of them. When either side has
    /// usage of unknown cost the sum has no reported cost, and the caller
    /// estimates it from the tokens.
    pub(super) fn add_attempt(&mut self, earlier: &AiResponse) {
        fn plus(a: Option<u64>, b: Option<u64>) -> Option<u64> {
            match (a, b) {
                (Some(a), Some(b)) => Some(a + b),
                (a, b) => a.or(b),
            }
        }
        let unpriced =
            |r: &AiResponse| r.reported_cost_usd.is_none() && r.total_tokens().unwrap_or(0) > 0;
        self.reported_cost_usd = if unpriced(self) || unpriced(earlier) {
            None
        } else {
            match (self.reported_cost_usd, earlier.reported_cost_usd) {
                (Some(a), Some(b)) => Some(a + b),
                (a, b) => a.or(b),
            }
        };
        self.input_tokens = plus(self.input_tokens, earlier.input_tokens);
        self.output_tokens = plus(self.output_tokens, earlier.output_tokens);
        self.cache_creation_tokens =
            plus(self.cache_creation_tokens, earlier.cache_creation_tokens);
        self.cache_read_tokens = plus(self.cache_read_tokens, earlier.cache_read_tokens);
        if self.main_model.is_none() {
            self.main_model = earlier.main_model.clone();
        }
        let earlier_was_billed =
            earlier.reported_cost_usd.is_some() || earlier.total_tokens().unwrap_or(0) > 0;
        self.several_calls |= earlier.several_calls || earlier_was_billed;
    }

    /// Get total tokens (input + output)
    pub fn total_tokens(&self) -> Option<u64> {
        match (self.input_tokens, self.output_tokens) {
            (Some(input), Some(output)) => Some(input + output),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn billed(cost_usd: Option<f64>) -> AiResponse {
        let mut response = AiResponse::success_with_tokens("x".to_string(), 100, 10);
        response.reported_cost_usd = cost_usd;
        response
    }

    #[test]
    fn the_called_model_is_recorded_unless_the_provider_named_one() {
        let called = billed(None).ran_model(Some("asked"));
        assert_eq!(called.main_model.as_deref(), Some("asked"));
        assert_eq!(
            called.ran_model(Some("b")).main_model.as_deref(),
            Some("asked")
        );
        let refused = AiResponse::error("refused".to_string()).ran_model(Some("asked"));
        assert_eq!(refused.main_model, None);
    }

    #[test]
    fn an_answer_accounts_for_the_attempts_before_it() {
        let mut answer = billed(Some(0.25));
        answer.add_attempt(&billed(Some(0.5)));
        assert_eq!(answer.reported_cost_usd, Some(0.75));
        assert_eq!(answer.total_tokens(), Some(220));

        assert!(answer.several_calls);

        // An attempt that used nothing changes nothing.
        answer.add_attempt(&AiResponse::error("refused".to_string()));
        assert_eq!(answer.reported_cost_usd, Some(0.75));
        assert_eq!(answer.total_tokens(), Some(220));

        let mut first = billed(None);
        first.add_attempt(&AiResponse::error("refused".to_string()));
        assert!(!first.several_calls);

        // Part of the sum has no known cost, so the sum has none.
        answer.add_attempt(&billed(None));
        assert_eq!(answer.reported_cost_usd, None);
        assert_eq!(answer.total_tokens(), Some(330));
    }

    #[test]
    fn test_ai_response_success() {
        let response = AiResponse::success("Hello!".to_string());
        assert!(response.success);
        assert_eq!(response.output, "Hello!");
        assert!(response.error.is_none());
        assert!(response.input_tokens.is_none());
        assert!(response.output_tokens.is_none());
        assert!(response.total_tokens().is_none());
    }

    #[test]
    fn test_ai_response_success_with_tokens() {
        let response = AiResponse::success_with_tokens("Hello!".to_string(), 100, 50);
        assert!(response.success);
        assert_eq!(response.output, "Hello!");
        assert!(response.error.is_none());
        assert_eq!(response.input_tokens, Some(100));
        assert_eq!(response.output_tokens, Some(50));
        assert_eq!(response.total_tokens(), Some(150));
    }

    #[test]
    fn test_ai_response_failure() {
        let response = AiResponse::error("Connection failed".to_string());
        assert!(!response.success);
        assert!(response.error.is_some());
        assert_eq!(response.error, Some("Connection failed".to_string()));
        assert!(response.input_tokens.is_none());
        assert!(response.output_tokens.is_none());
    }

    #[test]
    fn test_ai_response_failure_with_output() {
        let response = AiResponse::error_with_output(
            "partial output".to_string(),
            "Error occurred".to_string(),
        );
        assert!(!response.success);
        assert_eq!(response.output, "partial output");
        assert_eq!(response.error, Some("Error occurred".to_string()));
    }
}
