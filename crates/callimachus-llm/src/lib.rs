// `async_trait` expands `async fn` into a `#[must_use]` fn returning a boxed future, which
// newer stable clippy flags as `double_must_use`. Macro-generated, so allow it crate-wide.
#![allow(clippy::double_must_use)]

mod anthropic;
pub mod budget;
mod claude_code;
pub mod concurrency;
mod dry_run;
pub mod embedding;
pub mod error;
pub mod estimating;
mod failing;
pub mod models;
mod openai_embed;
pub mod pricing;
mod provider;
mod rate_limit;
mod resolve;
mod stable_sampling;
pub mod tally;
mod voyage;

pub use anthropic::AnthropicApiProvider;
pub use budget::{CallSizeEstimator, EstimatorKey, ModelFamily, TokenBudget, model_family_of};
pub use claude_code::ClaudeCodeProvider;
pub use concurrency::{AdaptiveLimiter, ConcurrencyStats, RateLimitSnapshot};
pub use dry_run::DryRunProvider;
pub use embedding::EmbeddingProvider;
pub use error::LlmError;
pub use estimating::EstimatingProvider;
pub use failing::FailingProvider;
pub use openai_embed::OpenAiEmbeddingProvider;
pub use provider::{CompletionRequest, CompletionResponse, LlmProvider, ProviderUsage, model_tier};
pub use resolve::{
    EmbeddingProviderConfig, ProviderConfig, auto_detect, build as build_provider,
    build_embedding_provider,
};
pub use stable_sampling::{StableSamplingProvider, seed_from_prompt};
pub use tally::TallyProvider;
pub use voyage::VoyageEmbeddingProvider;
