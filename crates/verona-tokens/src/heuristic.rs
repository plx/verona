//! A conservative heuristic estimator for when no tokenizer is available.
//!
//! Owned by #58: Token estimator trait, heuristic fallback, and count cache.
//!
//! The heuristic counts one token per [`DEFAULT_BYTES_PER_TOKEN`] bytes of
//! UTF-8, rounded up. Modern byte-level BPE tokenizers average closer to
//! four bytes per token on English prose and code, and about three bytes
//! (one character) per token on CJK text, so three bytes per token usually
//! over-counts. Over-counting is the safe direction: it can waste some
//! context, but it does not overflow a context window.
//!
//! Because the count depends only on byte length, it is monotonic in input
//! length: a longer text never counts fewer tokens than a shorter one.

use std::num::NonZeroU64;

use async_trait::async_trait;

use crate::estimator::{
    CountRequest, EstimateError, Precision, TokenEstimate, TokenEstimator, TokenizerFamily,
};

/// The default number of UTF-8 bytes the heuristic counts as one token.
pub const DEFAULT_BYTES_PER_TOKEN: NonZeroU64 = NonZeroU64::new(3).expect("3 is non-zero");

/// Tokens the heuristic adds for each message of a whole request, covering
/// role markers and message framing.
pub const MESSAGE_OVERHEAD_TOKENS: u64 = 4;

/// Tokens the heuristic adds once per whole request, covering the request's
/// own framing.
pub const REQUEST_OVERHEAD_TOKENS: u64 = 8;

/// Estimates tokens from UTF-8 byte length, erring toward over-counting.
///
/// Its estimates have [`Precision::Heuristic`] and its family is
/// [`TokenizerFamily::HEURISTIC`].
#[derive(Debug, Clone)]
pub struct HeuristicEstimator {
    family: TokenizerFamily,
    bytes_per_token: NonZeroU64,
}

impl Default for HeuristicEstimator {
    fn default() -> Self {
        Self::new()
    }
}

impl HeuristicEstimator {
    /// Creates a heuristic with [`DEFAULT_BYTES_PER_TOKEN`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            family: TokenizerFamily::HEURISTIC,
            bytes_per_token: DEFAULT_BYTES_PER_TOKEN,
        }
    }

    /// Creates a heuristic that counts one token per `bytes_per_token`
    /// bytes, under its own family so cached counts do not mix with the
    /// default heuristic's.
    #[must_use]
    pub fn with_bytes_per_token(bytes_per_token: NonZeroU64) -> Self {
        let family = if bytes_per_token == DEFAULT_BYTES_PER_TOKEN {
            TokenizerFamily::HEURISTIC
        } else {
            TokenizerFamily::new(format!("heuristic-{bytes_per_token}"))
        };
        Self {
            family,
            bytes_per_token,
        }
    }

    /// The number of bytes counted as one token.
    #[must_use]
    pub const fn bytes_per_token(&self) -> NonZeroU64 {
        self.bytes_per_token
    }

    fn tokens(&self, text: &str) -> u64 {
        // `usize` is at most 64 bits on every supported target.
        let bytes = u64::try_from(text.len()).unwrap_or(u64::MAX);
        bytes.div_ceil(self.bytes_per_token.get())
    }
}

#[async_trait]
impl TokenEstimator for HeuristicEstimator {
    fn family(&self) -> &TokenizerFamily {
        &self.family
    }

    fn count_text(&self, text: &str) -> TokenEstimate {
        TokenEstimate::new(self.tokens(text), Precision::Heuristic)
    }

    /// Sums the heuristic count of every part of the request, plus
    /// [`MESSAGE_OVERHEAD_TOKENS`] per message and
    /// [`REQUEST_OVERHEAD_TOKENS`] once.
    async fn count_request(
        &self,
        request: &CountRequest,
    ) -> Result<Option<TokenEstimate>, EstimateError> {
        let system = request.system.as_deref().map_or(0, |s| self.tokens(s));
        let messages = request.messages.iter().fold(0u64, |sum, message| {
            sum.saturating_add(self.tokens(&message.role))
                .saturating_add(self.tokens(&message.text))
                .saturating_add(MESSAGE_OVERHEAD_TOKENS)
        });
        let tools = request
            .tools
            .iter()
            .fold(0u64, |sum, tool| sum.saturating_add(self.tokens(tool)));
        let total = REQUEST_OVERHEAD_TOKENS
            .saturating_add(system)
            .saturating_add(messages)
            .saturating_add(tools);
        Ok(Some(TokenEstimate::new(total, Precision::Heuristic)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimator::CountMessage;
    use verona_types::BaselineTokens;

    const SAMPLES: &[&str] = &[
        "",
        "a",
        "hello world",
        "fn main() { println!(\"hi\"); }\n",
        "日本語のテキスト",
        "emoji 🙂🎉 and accents: café, naïve",
        "    \t\n\n   ",
    ];

    #[test]
    fn empty_text_is_zero_tokens() {
        assert_eq!(
            HeuristicEstimator::new().count_text("").tokens,
            BaselineTokens::ZERO
        );
    }

    #[test]
    fn counts_round_up() {
        let est = HeuristicEstimator::new();
        assert_eq!(est.count_text("a").tokens.get(), 1);
        assert_eq!(est.count_text("abc").tokens.get(), 1);
        assert_eq!(est.count_text("abcd").tokens.get(), 2);
        assert_eq!(est.count_text("日").tokens.get(), 1);
    }

    #[test]
    fn estimates_are_heuristic() {
        let est = HeuristicEstimator::new();
        assert_eq!(est.count_text("x").precision, Precision::Heuristic);
        assert_eq!(est.family(), &TokenizerFamily::HEURISTIC);
    }

    #[test]
    fn monotonic_when_appending() {
        let est = HeuristicEstimator::new();
        for a in SAMPLES {
            for b in SAMPLES {
                let joined = format!("{a}{b}");
                assert!(est.count_text(&joined).tokens >= est.count_text(a).tokens);
            }
        }
    }

    #[test]
    fn monotonic_in_length_across_unrelated_texts() {
        let est = HeuristicEstimator::new();
        for a in SAMPLES {
            for b in SAMPLES {
                if a.len() <= b.len() {
                    assert!(est.count_text(a).tokens <= est.count_text(b).tokens);
                }
            }
        }
    }

    #[test]
    fn monotonic_over_every_prefix() {
        let est = HeuristicEstimator::new();
        let text = SAMPLES.concat();
        let mut previous = BaselineTokens::ZERO;
        for (end, _) in text.char_indices().skip(1).chain([(text.len(), ' ')]) {
            let tokens = est.count_text(&text[..end]).tokens;
            assert!(tokens >= previous);
            previous = tokens;
        }
    }

    #[test]
    fn custom_ratio_gets_its_own_family() {
        let four = NonZeroU64::new(4).expect("non-zero");
        let est = HeuristicEstimator::with_bytes_per_token(four);
        assert_eq!(est.count_text("abcdefgh").tokens.get(), 2);
        assert_eq!(est.family().as_str(), "heuristic-4");
        let default = HeuristicEstimator::with_bytes_per_token(DEFAULT_BYTES_PER_TOKEN);
        assert_eq!(default.family(), &TokenizerFamily::HEURISTIC);
    }

    #[test]
    fn whole_request_adds_overhead() {
        let est = HeuristicEstimator::new();
        let request = CountRequest {
            model: "any".into(),
            system: Some("abc".into()),
            messages: vec![CountMessage {
                role: "user".into(),
                text: "abcdef".into(),
            }],
            tools: vec!["{}".into()],
        };
        let estimate = futures::executor::block_on(est.count_request(&request))
            .expect("heuristic never fails")
            .expect("heuristic counts requests");
        // 8 request + 1 system + (2 role + 2 text + 4 message) + 1 tool.
        assert_eq!(estimate.tokens.get(), 18);
        assert_eq!(estimate.precision, Precision::Heuristic);
    }
}
