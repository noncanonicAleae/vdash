//! Provider-independent token counts. Cache reads are separate from fresh input.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    /// Includes any usage for which the CLI supplied only a total.
    pub total_tokens: u64,
}

impl TokenUsage {
    pub fn total_only(total_tokens: u64) -> Self {
        Self {
            total_tokens,
            ..Self::default()
        }
    }

    fn split(input: u64, cached: u64, output: u64) -> Self {
        Self {
            input_tokens: input,
            cached_input_tokens: cached,
            output_tokens: output,
            total_tokens: input.saturating_add(cached).saturating_add(output),
        }
    }

    pub fn codex(u: &Value) -> Option<Self> {
        let input = u["input_tokens"].as_u64()?;
        let output = u["output_tokens"].as_u64()?;
        let cached = u["cached_input_tokens"]
            .as_u64()
            .filter(|n| *n <= input)
            .unwrap_or(0);
        Some(Self::split(input - cached, cached, output))
    }

    pub(super) fn claude(u: &Value) -> Option<Self> {
        let fresh = u["input_tokens"]
            .as_u64()?
            .saturating_add(u["cache_creation_input_tokens"].as_u64().unwrap_or(0));
        Some(Self::split(
            fresh,
            u["cache_read_input_tokens"].as_u64().unwrap_or(0),
            u["output_tokens"].as_u64()?,
        ))
    }

    pub(super) fn gemini(u: &Value) -> Option<Self> {
        let total = u["total_tokens"].as_u64();
        let (Some(input), Some(output)) = (u["input_tokens"].as_u64(), u["output_tokens"].as_u64())
        else {
            return total.map(Self::total_only);
        };
        let cached = u["cache_read_tokens"]
            .as_u64()
            .filter(|n| *n <= input)
            .unwrap_or(0);
        // agy reports cache reads within input. Count thinking once even when
        // output already includes it, using the provider's total when available.
        let total = total.unwrap_or_else(|| {
            input
                .saturating_add(output)
                .saturating_add(u["thinking_tokens"].as_u64().unwrap_or(0))
        });
        if total < input.saturating_add(output) {
            return Some(Self::total_only(total));
        }
        Some(Self::split(input - cached, cached, total - input))
    }

    // Treat a counter reset as a fresh report rather than undercharging.
    pub fn since(self, prev: Self) -> Self {
        if self.input_tokens < prev.input_tokens
            || self.cached_input_tokens < prev.cached_input_tokens
            || self.output_tokens < prev.output_tokens
            || self.total_tokens < prev.total_tokens
        {
            return self;
        }
        Self {
            input_tokens: self.input_tokens - prev.input_tokens,
            cached_input_tokens: self.cached_input_tokens - prev.cached_input_tokens,
            output_tokens: self.output_tokens - prev.output_tokens,
            total_tokens: self.total_tokens - prev.total_tokens,
        }
    }

    pub fn add(&mut self, other: Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(other.cached_input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn provider_cache_semantics() {
        let expected = Some(TokenUsage::split(7, 9, 4));
        assert_eq!(
            TokenUsage::codex(&json!({"input_tokens":16,"cached_input_tokens":9,
            "output_tokens":4,"reasoning_output_tokens":2})),
            expected
        );
        assert_eq!(
            TokenUsage::claude(&json!({"input_tokens":5,"cache_creation_input_tokens":2,
            "cache_read_input_tokens":9,"output_tokens":4})),
            expected
        );
        assert_eq!(
            TokenUsage::gemini(&json!({"input_tokens":16,"cache_read_tokens":9,
            "output_tokens":3,"thinking_tokens":1,"total_tokens":20})),
            expected
        );
        assert_eq!(
            TokenUsage::gemini(&json!({"total_tokens":20})),
            Some(TokenUsage::total_only(20))
        );
        assert_eq!(
            TokenUsage::codex(&json!({"input_tokens":4,"cached_input_tokens":9,"output_tokens":3})),
            Some(TokenUsage::split(4, 0, 3))
        );
        assert_eq!(TokenUsage::claude(&json!({})), None);
    }
}
