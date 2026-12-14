#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("rate limited; retry after {retry_after_secs}s")]
    RateLimited { retry_after_secs: u64 },

    #[error("subscription quota exhausted: {message}")]
    QuotaExhausted {
        message: String,
        resets_at: Option<String>,
    },

    #[error("request failed ({status}): {message}")]
    ApiError { status: u16, message: String },

    #[error(
        "response truncated: stop_reason=max_tokens with no text (model={model}, max_tokens={max_tokens}); thinking likely consumed the budget — raise max_tokens"
    )]
    MaxTokensExhausted {
        model: String,
        max_tokens: u32,
        input_tokens: u32,
        output_tokens: u32,
    },

    #[error("model refused the request (stop_reason=refusal)")]
    Refused {
        input_tokens: u32,
        output_tokens: u32,
    },

    #[error("subprocess error: {0}")]
    Subprocess(String),

    #[error("timeout after {timeout_secs}s")]
    Timeout { timeout_secs: u64 },

    #[error("no provider configured (set ANTHROPIC_API_KEY or install claude CLI)")]
    NoProvider,

    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, LlmError>;

impl LlmError {
    /// Input tokens the API billed for a call that failed after completing
    /// (refusal / truncation), so callers can keep cap accounting honest.
    pub fn billed_input_tokens(&self) -> u64 {
        match self {
            LlmError::MaxTokensExhausted { input_tokens, .. }
            | LlmError::Refused { input_tokens, .. } => u64::from(*input_tokens),
            _ => 0,
        }
    }

    /// Output tokens the API billed for a call that failed after completing
    /// (refusal / truncation; thinking can consume the whole budget).
    pub fn billed_output_tokens(&self) -> u64 {
        match self {
            LlmError::MaxTokensExhausted { output_tokens, .. }
            | LlmError::Refused { output_tokens, .. } => u64::from(*output_tokens),
            _ => 0,
        }
    }
}
