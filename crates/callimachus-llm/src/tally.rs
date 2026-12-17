//! A provider decorator that tallies, for every request it forwards, the input
//! tokens an estimate would have predicted from the prompt's size. Recorded
//! next to the actual tokens in the run log, the two give the ratio that
//! calibrates the next `--estimate`.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use crate::{
    budget::TokenBudget,
    concurrency::{AdaptiveLimiter, ConcurrencyStats},
    error::Result,
    estimating::estimate_input_tokens,
    provider::{CompletionRequest, CompletionResponse, LlmProvider, ProviderUsage},
};

/// Wraps a provider; `usage()` is the inner usage plus `estimated_input_tokens`.
pub struct TallyProvider {
    inner: Arc<dyn LlmProvider>,
    estimated_input: Arc<AtomicU64>,
}

impl TallyProvider {
    /// Wrap `inner`, returned as a trait object. Model variants made through
    /// `with_model_override` share the tally.
    pub fn wrap(inner: Arc<dyn LlmProvider>) -> Arc<dyn LlmProvider> {
        Arc::new(Self {
            inner,
            estimated_input: Arc::new(AtomicU64::new(0)),
        })
    }
}

#[async_trait::async_trait]
impl LlmProvider for TallyProvider {
    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse> {
        self.estimated_input
            .fetch_add(estimate_input_tokens(req.prompt.len(), 0), Ordering::SeqCst);
        self.inner.complete(req).await
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    fn supports_parallel(&self) -> bool {
        self.inner.supports_parallel()
    }

    fn usage(&self) -> ProviderUsage {
        ProviderUsage {
            estimated_input_tokens: self.estimated_input.load(Ordering::SeqCst),
            ..self.inner.usage()
        }
    }

    fn reset_usage(&self) {
        self.estimated_input.store(0, Ordering::SeqCst);
        self.inner.reset_usage()
    }

    async fn embed(&self, text: &str) -> Result<Vec<f32>> {
        self.inner.embed(text).await
    }

    fn supports_embeddings(&self) -> bool {
        self.inner.supports_embeddings()
    }

    fn with_model_override(&self, model: &str) -> Option<Arc<dyn LlmProvider>> {
        let inner = self.inner.with_model_override(model)?;
        Some(Arc::new(Self {
            inner,
            estimated_input: Arc::clone(&self.estimated_input),
        }))
    }

    async fn list_models(&self) -> Option<Result<Vec<crate::models::ModelInfo>>> {
        self.inner.list_models().await
    }

    async fn probe_rate_limits(&self) {
        self.inner.probe_rate_limits().await
    }

    fn concurrency_limiter(&self) -> Option<Arc<AdaptiveLimiter>> {
        self.inner.concurrency_limiter()
    }

    fn budget(&self) -> Option<Arc<TokenBudget>> {
        self.inner.budget()
    }

    fn concurrency_stats(&self) -> Option<ConcurrencyStats> {
        self.inner.concurrency_stats()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DryRunProvider;

    #[tokio::test]
    async fn tallies_prompt_size_and_forwards() {
        let dry = Arc::new(DryRunProvider::new());
        let tally = TallyProvider::wrap(dry.clone());
        tally
            .complete(CompletionRequest {
                prompt: "x".repeat(350),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(dry.call_count(), 1);
        assert_eq!(tally.usage().estimated_input_tokens, 100);
        tally.reset_usage();
        assert_eq!(tally.usage().estimated_input_tokens, 0);
    }
}
