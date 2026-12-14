use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{
    budget::{ModelFamily, TokenBudget, model_family_of},
    concurrency::{AdaptiveLimiter, ConcurrencyStats, RateLimitSnapshot},
    error::{LlmError, Result},
    models::{self, Family, ModelInfo, ThinkingMode},
    pricing,
    provider::{CompletionRequest, CompletionResponse, LlmProvider, ProviderUsage},
};

/// Resolved to the newest Haiku before any request is sent (see
/// `models::resolve_single_model`); never sent to the API as-is.
const DEFAULT_MODEL: &str = models::LATEST;
/// Used when a request sets no `max_tokens`. Requests that set a small budget
/// are protected from thinking by [`models::thinking_plan`]. Requests are
/// non-streaming.
const DEFAULT_MAX_TOKENS: u32 = 16000;
/// Page size for `GET /v1/models` (the API maximum).
const MODELS_PAGE_LIMIT: u32 = 1000;
const ANTHROPIC_VERSION: &str = "2023-06-01";
const MAX_RETRIES: u32 = 3;
/// Fixed safety-cap semaphore width (the budget gate is the real control).
const SAFETY_CAP: u32 = 64;

#[derive(Debug)]
pub struct AnthropicApiProvider {
    client: reqwest::Client,
    api_key: String,
    base_url: String,
    default_model: String,
    /// Explicit `output_config.effort`; `None` picks a per-family default.
    effort: Option<String>,
    /// How thinking is handled on generation-5+ models; see [`models::thinking_plan`].
    thinking: ThinkingMode,
    usage: Arc<Mutex<ProviderUsage>>,
    /// Shared fixed safety-cap limiter.
    limiter: Arc<AdaptiveLimiter>,
    /// Shared token-budget admission controller (per model family).
    budget: Arc<TokenBudget>,
}

/// Non-secret fingerprint of an API key for log lines: the last 8
/// characters, prefixed with an ellipsis. Never returns more than the
/// trailing 8 chars, so the full key cannot leak through logs.
///
/// Keys shorter than 8 chars are rendered in full (still only what the
/// caller already holds in plaintext); this never exposes *more* than the key.
fn key_fingerprint(api_key: &str) -> String {
    let chars: Vec<char> = api_key.chars().collect();
    let start = chars.len().saturating_sub(8);
    let suffix: String = chars[start..].iter().collect();
    format!("…{suffix}")
}

impl AnthropicApiProvider {
    /// Construct from environment. Returns `LlmError::NoProvider` if
    /// `ANTHROPIC_API_KEY` is not set.
    pub fn from_env() -> Result<Self> {
        let api_key = std::env::var("ANTHROPIC_API_KEY").map_err(|_| LlmError::NoProvider)?;
        Ok(Self::new(api_key, None, None))
    }

    /// Construct with explicit key and optional overrides.
    pub fn new(api_key: String, model: Option<String>, base_url: Option<String>) -> Self {
        tracing::info!(
            "[pipeline] provider = Anthropic API  key = {}",
            key_fingerprint(&api_key)
        );
        AnthropicApiProvider {
            client: reqwest::Client::new(),
            api_key,
            base_url: base_url
                .unwrap_or_else(|| "https://api.anthropic.com/v1/messages".to_string()),
            default_model: model.unwrap_or_else(|| DEFAULT_MODEL.to_string()),
            effort: None,
            thinking: ThinkingMode::default(),
            usage: Arc::new(Mutex::new(ProviderUsage::default())),
            limiter: Arc::new(AdaptiveLimiter::new_fixed(SAFETY_CAP, "anthropic")),
            budget: Arc::new(TokenBudget::new("anthropic")),
        }
    }

    /// Create a variant of this provider that uses `model` as its default.
    ///
    /// The returned provider **shares** the same `reqwest::Client` (connection
    /// pool), `api_key`, `base_url`, `Arc<Mutex<ProviderUsage>>`,
    /// `Arc<AdaptiveLimiter>`, and `Arc<TokenBudget>` with the parent.
    /// Cost, token accounting, and budget adaptation therefore accumulate in
    /// one place across all tier variants.
    pub fn with_model(&self, model: impl Into<String>) -> AnthropicApiProvider {
        AnthropicApiProvider {
            client: self.client.clone(),
            api_key: self.api_key.clone(),
            base_url: self.base_url.clone(),
            default_model: model.into(),
            effort: self.effort.clone(),
            thinking: self.thinking,
            usage: Arc::clone(&self.usage),
            limiter: Arc::clone(&self.limiter),
            budget: Arc::clone(&self.budget),
        }
    }

    /// Override `output_config.effort` (`"low"`, `"medium"`, `"high"`, ...) for
    /// generation-5+ models. Default: `medium` for Opus, `low` for Haiku/Sonnet.
    pub fn with_effort(mut self, effort: impl Into<String>) -> Self {
        self.effort = Some(effort.into());
        self
    }

    /// Override the thinking policy (`[llm] thinking`). Default: off when
    /// possible, headroom otherwise.
    pub fn with_thinking(mut self, thinking: ThinkingMode) -> Self {
        self.thinking = thinking;
        self
    }

    /// Effort to send for `model`; `None` for models that don't take it.
    fn effort_for(&self, model: &str) -> Option<String> {
        if !models::is_restricted_generation(model) {
            return None;
        }
        Some(self.effort.clone().unwrap_or_else(|| {
            match models::Family::of(model) {
                Some(Family::Opus) => "medium",
                _ => "low",
            }
            .to_string()
        }))
    }

    /// `GET /v1/models` URL derived from the messages URL.
    fn models_url(&self) -> String {
        match self.base_url.strip_suffix("/messages") {
            Some(root) => format!("{root}/models"),
            None => format!("{}/v1/models", self.base_url.trim_end_matches('/')),
        }
    }

    async fn fetch_models(&self) -> Result<Vec<ModelInfo>> {
        #[derive(Deserialize)]
        struct Page {
            data: Vec<ModelInfo>,
            #[serde(default)]
            has_more: bool,
            last_id: Option<String>,
        }
        let url = self.models_url();
        let mut all = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let mut query = vec![("limit", MODELS_PAGE_LIMIT.to_string())];
            if let Some(id) = &after {
                query.push(("after_id", id.clone()));
            }
            let resp = self
                .client
                .get(&url)
                .query(&query)
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", ANTHROPIC_VERSION)
                .send()
                .await
                .map_err(|e| LlmError::Other(e.to_string()))?;
            let status = resp.status();
            if !status.is_success() {
                let message = resp
                    .json::<ApiErrorBody>()
                    .await
                    .map(|b| b.error.message)
                    .unwrap_or_else(|_| "unknown error".to_string());
                return Err(LlmError::ApiError {
                    status: status.as_u16(),
                    message,
                });
            }
            let page: Page = resp
                .json()
                .await
                .map_err(|e| LlmError::Other(e.to_string()))?;
            all.extend(page.data);
            match (page.has_more, page.last_id) {
                (true, Some(id)) => after = Some(id),
                _ => return Ok(all),
            }
        }
    }

    fn model_family(&self) -> ModelFamily {
        model_family_of(&self.default_model)
    }
}

// ---------- Anthropic API wire types ----------

#[derive(Serialize)]
struct ApiRequest {
    model: String,
    max_tokens: u32,
    messages: Vec<ApiMessage>,
    /// Forwarded from [`CompletionRequest::temperature`]. Omitted from the wire
    /// when `None` so the API applies its own default.
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    /// Only sent for generation-5+ models; see [`AnthropicApiProvider::effort_for`].
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<OutputConfig>,
    /// Only sent where the API allows switching thinking off; see
    /// [`models::thinking_plan`].
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<Thinking>,
}

/// `thinking` param. Deliberately carries no fields besides `type`:
/// `between_tools` is rejected with any sibling.
#[derive(Serialize)]
struct Thinking {
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct OutputConfig {
    effort: String,
}

#[derive(Serialize)]
struct ApiMessage {
    role: String,
    content: String,
}

#[derive(Deserialize)]
struct ApiResponse {
    content: Vec<ContentBlock>,
    model: String,
    usage: ApiUsage,
    #[serde(default)]
    stop_reason: Option<String>,
}

#[derive(Deserialize)]
struct ContentBlock {
    #[serde(rename = "type")]
    kind: String,
    text: Option<String>,
}

#[derive(Deserialize)]
struct ApiUsage {
    input_tokens: u32,
    output_tokens: u32,
}

#[derive(Deserialize)]
struct ApiErrorBody {
    error: ApiErrorDetail,
}

#[derive(Deserialize)]
struct ApiErrorDetail {
    message: String,
}

// ---------- LlmProvider impl ----------

impl AnthropicApiProvider {
    async fn complete_inner(&self, req: CompletionRequest) -> Result<CompletionResponse> {
        use crate::budget::EstimatorKey;

        let model = req
            .model
            .clone()
            .unwrap_or_else(|| self.default_model.clone());
        if model == models::LATEST {
            return Err(LlmError::Other(
                "model \"latest\" was not resolved to a concrete id before the request; \
                 refusing to send it to the API"
                    .into(),
            ));
        }
        let requested_max_tokens = req.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS);
        let effort = self.effort_for(&model);
        let plan = models::thinking_plan(&model, self.thinking, effort.as_deref());
        // The request's budget is for the answer; headroom covers thinking.
        let max_tokens = requested_max_tokens.saturating_add(plan.headroom);
        let family = model_family_of(&model);
        let key = EstimatorKey::new(req.kind.clone(), req.pass.clone());

        let body = ApiRequest {
            model: model.clone(),
            max_tokens,
            messages: vec![ApiMessage {
                role: "user".to_string(),
                content: req.prompt.clone(),
            }],
            // Generation-5+ models 400 on non-default sampling params.
            temperature: req
                .temperature
                .filter(|_| !models::is_restricted_generation(&model)),
            output_config: effort.map(|effort| OutputConfig { effort }),
            thinking: plan.thinking_type.map(|kind| Thinking { kind }),
        };

        let mut last_err = LlmError::Other("no attempts made".to_string());

        for attempt in 0..MAX_RETRIES {
            // Acquisition order: budget reserve first, then safety-cap limiter.
            // The reservation is released (refunded) on error; settled on success.
            let reservation = self
                .budget
                .reserve(family, key.clone(), &req.prompt, max_tokens)
                .await;
            let _permit = self.limiter.acquire().await;

            let resp = self
                .client
                .post(&self.base_url)
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", ANTHROPIC_VERSION)
                .header("content-type", "application/json")
                .json(&body)
                .send()
                .await
                .map_err(|e| LlmError::Other(e.to_string()))?;

            let status = resp.status();

            if status.is_success() {
                let snap = parse_rate_limit_headers(resp.headers());

                let api_resp: ApiResponse = resp
                    .json()
                    .await
                    .map_err(|e| LlmError::Other(e.to_string()))?;

                let text = api_resp
                    .content
                    .into_iter()
                    .filter(|b| b.kind == "text")
                    .filter_map(|b| b.text)
                    .collect::<Vec<_>>()
                    .join("");

                let input_tokens = api_resp.usage.input_tokens as u64;
                let output_tokens = api_resp.usage.output_tokens as u64;
                let cost = pricing::estimate_cost_usd(&api_resp.model, input_tokens, output_tokens);

                let mut u = self.usage.lock().unwrap();
                u.input_tokens += input_tokens;
                u.output_tokens += output_tokens;
                u.cost_usd += cost;
                u.calls += 1;
                drop(u);

                // Settle the reservation with actual usage and authoritative headers.
                if let Some(snap) = snap {
                    reservation.settle(input_tokens, output_tokens, snap);
                }
                // If no headers, reservation drops here → full estimate refunded.

                // Billed either way; but never hand back an empty string as a result.
                match api_resp.stop_reason.as_deref() {
                    Some("refusal") => {
                        self.usage.lock().unwrap().refused_calls += 1;
                        return Err(LlmError::Refused {
                            input_tokens: api_resp.usage.input_tokens,
                            output_tokens: api_resp.usage.output_tokens,
                        });
                    }
                    Some("max_tokens") if text.is_empty() => {
                        self.usage.lock().unwrap().truncated_calls += 1;
                        return Err(LlmError::MaxTokensExhausted {
                            model: model.clone(),
                            max_tokens,
                            input_tokens: api_resp.usage.input_tokens,
                            output_tokens: api_resp.usage.output_tokens,
                        });
                    }
                    _ => {}
                }

                return Ok(CompletionResponse {
                    text,
                    input_tokens: api_resp.usage.input_tokens,
                    output_tokens: api_resp.usage.output_tokens,
                    model_used: api_resp.model,
                });
            }

            let status_code = status.as_u16();

            let message = resp
                .json::<ApiErrorBody>()
                .await
                .map(|b| b.error.message)
                .unwrap_or_else(|_| "unknown error".to_string());

            match status_code {
                429 => {
                    let backoff_secs: u64 = match attempt {
                        0 => 1,
                        1 => 4,
                        _ => 16,
                    };
                    last_err = LlmError::RateLimited {
                        retry_after_secs: backoff_secs,
                    };
                    // Notify the budget about the 429 before dropping the reservation.
                    self.budget
                        .on_429(family, Duration::from_secs(backoff_secs), &key);
                    // Drop reservation (refund) and permit before sleeping.
                    drop(reservation);
                    drop(_permit);
                    if attempt + 1 < MAX_RETRIES {
                        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                    }
                }
                500 | 529 => {
                    last_err = LlmError::ApiError {
                        status: status_code,
                        message,
                    };
                    drop(reservation);
                    drop(_permit);
                    if attempt + 1 < MAX_RETRIES {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
                _ => {
                    // Other 4xx — no retry.
                    return Err(LlmError::ApiError {
                        status: status_code,
                        message,
                    });
                }
            }
        }

        Err(last_err)
    }
}

#[async_trait::async_trait]
impl LlmProvider for AnthropicApiProvider {
    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse> {
        let result = self.complete_inner(req).await;
        // Refusals and truncations are counted on their own (they were 200s).
        if let Err(e) = &result
            && !matches!(
                e,
                LlmError::Refused { .. } | LlmError::MaxTokensExhausted { .. }
            )
        {
            self.usage.lock().unwrap().failed_calls += 1;
        }
        result
    }

    fn name(&self) -> &str {
        &self.default_model
    }

    fn supports_parallel(&self) -> bool {
        true
    }

    fn usage(&self) -> ProviderUsage {
        ProviderUsage {
            tracks_outcomes: true,
            ..self.usage.lock().unwrap().clone()
        }
    }

    fn reset_usage(&self) {
        *self.usage.lock().unwrap() = ProviderUsage::default();
    }

    /// Anthropic does not currently offer an embeddings API.
    async fn embed(&self, _text: &str) -> Result<Vec<f32>> {
        Err(LlmError::Other(
            "Anthropic API does not support embeddings; configure an embedding provider \
             (e.g. set OPENAI_API_KEY and embedding.provider = \"openai\" in config)"
                .into(),
        ))
    }

    fn supports_embeddings(&self) -> bool {
        false
    }

    async fn list_models(&self) -> Option<Result<Vec<ModelInfo>>> {
        Some(self.fetch_models().await)
    }

    /// Build a variant of this provider that defaults to `model`.
    fn with_model_override(&self, model: &str) -> Option<Arc<dyn LlmProvider>> {
        Some(Arc::new(self.with_model(model)))
    }

    /// Make a minimal 1-token probe request to seed the budget for this
    /// model's family before the first real pass begins.
    ///
    /// Failures are logged as warnings and ignored — the budget will still
    /// seed on the first real request.
    async fn probe_rate_limits(&self) {
        let family = self.model_family();
        if self.budget.is_initialized(&family) {
            return;
        }
        let req = CompletionRequest {
            prompt: "hi".to_string(),
            model: None,
            max_tokens: Some(1),
            chunk_id: None,
            kind: "probe".to_string(),
            pass: "probe".to_string(),
            ..Default::default()
        };
        match self.complete(req).await {
            Ok(_) => {
                tracing::info!(
                    "[pipeline] rate limits discovered: family={family} label={}",
                    self.budget.label(),
                );
            }
            // A 1-token probe on a thinking model legitimately truncates; the
            // headers were still read, so the budget is seeded.
            Err(LlmError::MaxTokensExhausted { .. }) => {
                tracing::info!(
                    "[pipeline] rate limits discovered: family={family} label={}",
                    self.budget.label(),
                );
            }
            Err(e) => {
                tracing::warn!("[pipeline] probe_rate_limits failed for family={family}: {e}");
            }
        }
    }

    fn concurrency_limiter(&self) -> Option<Arc<AdaptiveLimiter>> {
        Some(Arc::clone(&self.limiter))
    }

    fn budget(&self) -> Option<Arc<TokenBudget>> {
        Some(Arc::clone(&self.budget))
    }

    fn concurrency_stats(&self) -> Option<ConcurrencyStats> {
        Some(self.limiter.stats())
    }
}

// ─── Header parsing ───────────────────────────────────────────────────────────

/// Parse Anthropic rate-limit headers from a response.
///
/// Returns `None` if the required `anthropic-ratelimit-requests-limit` header
/// is absent or unparseable.
fn parse_rate_limit_headers(headers: &reqwest::header::HeaderMap) -> Option<RateLimitSnapshot> {
    let get_u64 = |name: &str| -> Option<u64> {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse().ok())
    };
    let get_u32 = |name: &str| -> Option<u32> {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse().ok())
    };
    let get_datetime = |name: &str| -> Option<chrono::DateTime<chrono::Utc>> {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc))
    };

    let requests_limit = get_u32("anthropic-ratelimit-requests-limit")?;
    let requests_remaining = get_u32("anthropic-ratelimit-requests-remaining").unwrap_or(0);
    let tokens_limit = get_u64("anthropic-ratelimit-tokens-limit").unwrap_or(0);
    let tokens_remaining = get_u64("anthropic-ratelimit-tokens-remaining").unwrap_or(0);
    let requests_reset = get_datetime("anthropic-ratelimit-requests-reset");
    let tokens_reset = get_datetime("anthropic-ratelimit-tokens-reset");

    Some(RateLimitSnapshot {
        requests_limit,
        requests_remaining,
        tokens_limit,
        tokens_remaining,
        requests_reset,
        tokens_reset,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn make_success_body(text: &str, model: &str) -> serde_json::Value {
        serde_json::json!({
            "id": "msg_test",
            "type": "message",
            "role": "assistant",
            "model": model,
            "content": [{"type": "text", "text": text}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 20}
        })
    }

    fn make_error_body(message: &str) -> serde_json::Value {
        serde_json::json!({"error": {"type": "error", "message": message}})
    }

    fn provider_with_base_url(base_url: &str) -> AnthropicApiProvider {
        AnthropicApiProvider::new(
            "test-key".to_string(),
            Some(models::HAIKU.to_string()),
            Some(base_url.to_string()),
        )
    }

    fn req(prompt: &str) -> CompletionRequest {
        CompletionRequest {
            prompt: prompt.to_string(),
            model: None,
            max_tokens: None,
            chunk_id: None,
            kind: "test".to_string(),
            pass: "test".to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn successful_completion() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(header("x-api-key", "test-key"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(make_success_body("Hello!", "claude-haiku-4-5")),
            )
            .mount(&server)
            .await;

        let p = provider_with_base_url(&server.uri());
        let res = p.complete(req("hi")).await.unwrap();
        assert_eq!(res.text, "Hello!");
        assert_eq!(res.input_tokens, 10);
        assert_eq!(res.output_tokens, 20);
        assert_eq!(p.usage().calls, 1);
        assert!(p.usage().cost_usd > 0.0);
    }

    #[tokio::test]
    async fn rate_limit_returns_error_after_retries() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(429).set_body_json(make_error_body("rate limit exceeded")),
            )
            .mount(&server)
            .await;

        let p = provider_with_base_url(&server.uri());
        let err = p.complete(req("hi")).await.unwrap_err();
        assert!(matches!(err, LlmError::RateLimited { .. }));
    }

    #[tokio::test]
    async fn server_error_retries_then_fails() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(500).set_body_json(make_error_body("internal error")),
            )
            .mount(&server)
            .await;

        let p = provider_with_base_url(&server.uri());
        let err = p.complete(req("hi")).await.unwrap_err();
        assert!(matches!(err, LlmError::ApiError { status: 500, .. }));
    }

    #[tokio::test]
    async fn client_error_no_retry() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_json(make_error_body("bad request")))
            .expect(1) // must not retry
            .mount(&server)
            .await;

        let p = provider_with_base_url(&server.uri());
        let err = p.complete(req("hi")).await.unwrap_err();
        assert!(matches!(err, LlmError::ApiError { status: 400, .. }));
    }

    #[test]
    fn missing_api_key_returns_no_provider() {
        // SAFETY: single-threaded test, no concurrent env access.
        unsafe { std::env::remove_var("ANTHROPIC_API_KEY") };
        let err = AnthropicApiProvider::from_env().unwrap_err();
        assert!(matches!(err, LlmError::NoProvider));
    }

    #[test]
    fn name_and_parallel() {
        let p = AnthropicApiProvider::new("k".to_string(), None, None);
        assert_eq!(p.name(), "latest");
        assert!(p.supports_parallel());
    }

    #[test]
    fn name_reflects_configured_model() {
        let p = AnthropicApiProvider::new(
            "k".to_string(),
            Some("claude-haiku-4-5-20251001".to_string()),
            None,
        );
        assert_eq!(p.name(), "claude-haiku-4-5-20251001");
    }

    #[tokio::test]
    async fn with_model_sends_correct_model_on_wire() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(make_success_body("ok", "claude-haiku-4-5")),
            )
            .mount(&server)
            .await;

        let parent = provider_with_base_url(&server.uri());
        let variant = parent.with_model("claude-haiku-4-5");
        variant.complete(req("hello")).await.unwrap();

        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        let body: serde_json::Value = received[0].body_json().unwrap();
        assert_eq!(body["model"], "claude-haiku-4-5");
    }

    #[tokio::test]
    async fn with_model_shares_usage_with_parent() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(make_success_body("ok", "claude-haiku-4-5")),
            )
            .mount(&server)
            .await;

        let parent = provider_with_base_url(&server.uri());
        let variant = parent.with_model("model-b");

        parent.complete(req("call one")).await.unwrap();
        variant.complete(req("call two")).await.unwrap();

        assert_eq!(
            parent.usage().calls,
            2,
            "usage should be shared across variants"
        );
    }

    #[tokio::test]
    async fn rate_limit_headers_seed_budget() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("anthropic-ratelimit-requests-limit", "20000")
                    .insert_header("anthropic-ratelimit-requests-remaining", "18000")
                    .insert_header("anthropic-ratelimit-tokens-limit", "1000000")
                    .insert_header("anthropic-ratelimit-tokens-remaining", "900000")
                    .set_body_json(make_success_body("ok", "claude-haiku-4-5")),
            )
            .mount(&server)
            .await;

        let p = provider_with_base_url(&server.uri());
        assert!(!p.budget.is_initialized(&ModelFamily::Haiku));

        p.complete(req("hi")).await.unwrap();

        // After first successful call with rate-limit headers, budget should be seeded.
        assert!(
            p.budget.is_initialized(&ModelFamily::Haiku),
            "budget should be initialised after first response with headers"
        );
    }

    /// Permit is acquired *inside* the retry loop: after a 429 the slot is
    /// released before the backoff sleep so other concurrent entities can
    /// proceed.
    #[tokio::test]
    async fn permit_released_before_retry_sleep() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(
                ResponseTemplate::new(429).set_body_json(make_error_body("rate limit exceeded")),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(make_success_body("ok", "claude-haiku-4-5")),
            )
            .mount(&server)
            .await;

        // Use a fixed-width limiter of 1 to verify permit release before retry.
        let p = AnthropicApiProvider {
            client: reqwest::Client::new(),
            api_key: "test-key".to_string(),
            base_url: server.uri(),
            default_model: models::HAIKU.to_string(),
            effort: None,
            thinking: ThinkingMode::default(),
            usage: std::sync::Arc::new(std::sync::Mutex::new(
                crate::provider::ProviderUsage::default(),
            )),
            limiter: std::sync::Arc::new(crate::concurrency::AdaptiveLimiter::new_fixed(1, "test")),
            budget: std::sync::Arc::new(TokenBudget::new("test")),
        };

        let res = tokio::time::timeout(std::time::Duration::from_secs(5), p.complete(req("hi")))
            .await
            .expect("should not time out")
            .expect("second attempt should succeed");

        assert_eq!(res.text, "ok");
    }

    #[tokio::test]
    async fn probe_rate_limits_seeds_budget() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("anthropic-ratelimit-requests-limit", "20000")
                    .insert_header("anthropic-ratelimit-requests-remaining", "18000")
                    .insert_header("anthropic-ratelimit-tokens-limit", "1000000")
                    .insert_header("anthropic-ratelimit-tokens-remaining", "900000")
                    .set_body_json(make_success_body("ok", "claude-haiku-4-5")),
            )
            .mount(&server)
            .await;

        let p = provider_with_base_url(&server.uri());
        assert!(
            !p.budget.is_initialized(&ModelFamily::Haiku),
            "budget should start uninitialised"
        );

        use crate::provider::LlmProvider as _;
        p.probe_rate_limits().await;

        assert!(
            p.budget.is_initialized(&ModelFamily::Haiku),
            "budget should be initialised after probe"
        );

        // A second probe is a no-op.
        p.probe_rate_limits().await; // should not make another request
    }

    #[tokio::test]
    async fn missing_rate_limit_headers_leaves_budget_uninit() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(make_success_body("ok", "claude-haiku-4-5")),
            )
            .mount(&server)
            .await;

        let p = provider_with_base_url(&server.uri());
        p.complete(req("hi")).await.unwrap();

        // No rate-limit headers → budget stays uninitialised (passes through).
        assert!(!p.budget.is_initialized(&ModelFamily::Haiku));
    }

    #[test]
    fn key_fingerprint_returns_last_eight_chars() {
        let key = "sk-ant-api03-aaaaaaaaaaaaaaaa2doZYQAA";
        let fp = key_fingerprint(key);
        assert_eq!(fp, "…2doZYQAA");
        assert!(fp.contains("2doZYQAA"));
        assert!(!fp.contains(key));
        assert!(!fp.contains("sk-ant-api03"));
    }

    #[test]
    fn key_fingerprint_handles_short_keys() {
        assert_eq!(key_fingerprint("abc"), "…abc");
        assert_eq!(key_fingerprint(""), "…");
    }

    #[test]
    fn key_fingerprint_is_unicode_safe() {
        let key = "sk-ant-emojiové-✓2doZYQAA";
        let fp = key_fingerprint(key);
        assert!(fp.starts_with('…'));
        assert!(!fp.contains(key));
    }

    /// Snapshot guard: pins the exact provider-init log line so a future edit
    /// that accidentally substitutes the full key fails this test instead of
    /// leaking the key into logs.
    #[test]
    fn provider_init_log_line_snapshot() {
        let key = "sk-ant-api03-SECRETSECRETSECRET2doZYQAA";
        let rendered = format!(
            "[pipeline] provider = Anthropic API  key = {}",
            key_fingerprint(key)
        );
        assert_eq!(
            rendered,
            "[pipeline] provider = Anthropic API  key = …2doZYQAA"
        );
        assert!(!rendered.contains(key));
        assert!(!rendered.contains("SECRET"));
    }

    #[tokio::test]
    async fn with_model_shares_budget_with_parent() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("anthropic-ratelimit-requests-limit", "20000")
                    .insert_header("anthropic-ratelimit-requests-remaining", "18000")
                    .insert_header("anthropic-ratelimit-tokens-limit", "1000000")
                    .insert_header("anthropic-ratelimit-tokens-remaining", "900000")
                    .set_body_json(make_success_body("ok", "claude-haiku-4-5")),
            )
            .mount(&server)
            .await;

        let parent = provider_with_base_url(&server.uri());
        let variant = parent.with_model("claude-haiku-4-5");

        // parent and variant should share the same Arc<TokenBudget>.
        assert!(
            Arc::ptr_eq(&parent.budget, &variant.budget),
            "budget Arc should be shared across model variants"
        );

        variant.complete(req("hi")).await.unwrap();
    }

    // ---- 5.x request shape ----

    async fn sent_body(server: &MockServer) -> serde_json::Value {
        let reqs = server.received_requests().await.unwrap();
        serde_json::from_slice(
            &reqs
                .iter()
                .find(|r| r.method.as_str() == "POST")
                .unwrap()
                .body,
        )
        .unwrap()
    }

    async fn mock_ok(server: &MockServer, body: serde_json::Value) {
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn default_model_and_max_tokens_are_current() {
        let server = MockServer::start().await;
        mock_ok(&server, make_success_body("ok", models::HAIKU)).await;
        let p = provider_with_base_url(&server.uri());
        assert_eq!(p.name(), "claude-haiku-5-5");
        p.complete(req("hi")).await.unwrap();
        let body = sent_body(&server).await;
        assert_eq!(body["model"], "claude-haiku-5-5");
        assert_eq!(body["max_tokens"], 16000);
    }

    #[tokio::test]
    async fn effort_defaults_by_family_and_is_configurable() {
        for (model, want) in [
            ("claude-haiku-5-5", "low"),
            ("claude-sonnet-5-5", "low"),
            ("claude-opus-5-5", "medium"),
        ] {
            let server = MockServer::start().await;
            mock_ok(&server, make_success_body("ok", model)).await;
            let p = AnthropicApiProvider::new("k".into(), Some(model.into()), Some(server.uri()));
            p.complete(req("hi")).await.unwrap();
            assert_eq!(
                sent_body(&server).await["output_config"]["effort"],
                want,
                "{model}"
            );
        }

        let server = MockServer::start().await;
        mock_ok(&server, make_success_body("ok", "claude-sonnet-5-5")).await;
        let p = AnthropicApiProvider::new(
            "k".into(),
            Some("claude-sonnet-5-5".into()),
            Some(server.uri()),
        )
        .with_effort("high");
        p.complete(req("hi")).await.unwrap();
        assert_eq!(sent_body(&server).await["output_config"]["effort"], "high");
    }

    #[tokio::test]
    async fn older_models_get_no_output_config_but_keep_temperature() {
        let server = MockServer::start().await;
        mock_ok(&server, make_success_body("ok", "claude-sonnet-4-6")).await;
        let p = AnthropicApiProvider::new(
            "k".into(),
            Some("claude-sonnet-4-6".into()),
            Some(server.uri()),
        );
        let mut r = req("hi");
        r.temperature = Some(0.0);
        p.complete(r).await.unwrap();
        let body = sent_body(&server).await;
        assert!(body.get("output_config").is_none());
        assert_eq!(body["temperature"], 0.0);
    }

    #[tokio::test]
    async fn gen5_never_sends_temperature_or_seed_and_no_assistant_message() {
        let server = MockServer::start().await;
        mock_ok(&server, make_success_body("ok", models::SONNET)).await;
        let p =
            AnthropicApiProvider::new("k".into(), Some(models::SONNET.into()), Some(server.uri()));
        let mut r = req("hi");
        r.temperature = Some(0.0);
        r.seed = Some(42);
        p.complete(r).await.unwrap();
        let body = sent_body(&server).await;
        assert!(body.get("temperature").is_none());
        assert!(body.get("seed").is_none());
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.last().unwrap()["role"], "user", "no prefill");
    }

    #[tokio::test]
    async fn thinking_blocks_are_ignored() {
        let server = MockServer::start().await;
        mock_ok(
            &server,
            serde_json::json!({
                "id": "msg", "type": "message", "role": "assistant",
                "model": "claude-sonnet-5-5",
                "content": [
                    {"type": "thinking", "thinking": "hmm", "signature": "sig"},
                    {"type": "redacted_thinking", "data": "xyz"},
                    {"type": "text", "text": "answer"}
                ],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 2}
            }),
        )
        .await;
        let p = provider_with_base_url(&server.uri());
        assert_eq!(p.complete(req("hi")).await.unwrap().text, "answer");
    }

    #[tokio::test]
    async fn max_tokens_with_empty_text_is_an_error() {
        let server = MockServer::start().await;
        mock_ok(
            &server,
            serde_json::json!({
                "id": "msg", "type": "message", "role": "assistant",
                "model": "claude-sonnet-5-5",
                "content": [{"type": "thinking", "thinking": "long...", "signature": "s"}],
                "stop_reason": "max_tokens",
                "usage": {"input_tokens": 1, "output_tokens": 16000}
            }),
        )
        .await;
        let p = provider_with_base_url(&server.uri());
        let err = p.complete(req("hi")).await.unwrap_err();
        assert!(
            matches!(
                err,
                LlmError::MaxTokensExhausted {
                    model: _,
                    max_tokens: 16000,
                    input_tokens: 1,
                    output_tokens: 16000
                }
            ),
            "{err}"
        );
        assert!(err.to_string().contains("max_tokens"));
        assert!(err.to_string().contains("claude-haiku-5-5"), "{err}");
        assert_eq!(p.usage().truncated_calls, 1);
    }

    #[tokio::test]
    async fn max_tokens_with_partial_text_is_returned() {
        let server = MockServer::start().await;
        let mut body = make_success_body("partial", "claude-sonnet-5-5");
        body["stop_reason"] = "max_tokens".into();
        mock_ok(&server, body).await;
        let p = provider_with_base_url(&server.uri());
        assert_eq!(p.complete(req("hi")).await.unwrap().text, "partial");
    }

    /// Send one `max_tokens=600` request to `model` and return the wire body.
    async fn small_budget_body(
        model: &str,
        thinking: Option<ThinkingMode>,
        effort: Option<&str>,
    ) -> serde_json::Value {
        let server = MockServer::start().await;
        mock_ok(&server, make_success_body("ok", model)).await;
        let mut p = provider_with_base_url(&server.uri()).with_model(model);
        if let Some(t) = thinking {
            p = p.with_thinking(t);
        }
        if let Some(e) = effort {
            p = p.with_effort(e);
        }
        let mut r = req("hi");
        r.max_tokens = Some(600);
        p.complete(r).await.unwrap();
        sent_body(&server).await
    }

    #[tokio::test]
    async fn small_budget_thinking_shape_per_family() {
        let headroom = models::THINKING_HEADROOM;
        // (model, expected thinking field, expected max_tokens)
        let cases = [
            ("claude-haiku-5-5", Some("disabled"), 600),
            ("claude-sonnet-5-5", Some("between_tools"), 600),
            ("claude-opus-5-5", None, 600 + headroom),
            ("claude-opus-5-6", None, 600 + headroom),
            ("claude-fable-5-0", None, 600 + headroom),
            ("claude-haiku-4-5", None, 600),
            ("claude-sonnet-4-6", None, 600),
        ];
        for (model, thinking, max_tokens) in cases {
            let body = small_budget_body(model, None, None).await;
            match thinking {
                Some(t) => assert_eq!(
                    body["thinking"],
                    serde_json::json!({ "type": t }),
                    "{model}"
                ),
                None => assert!(body.get("thinking").is_none(), "{model}: {body}"),
            }
            assert_eq!(body["max_tokens"], max_tokens, "{model}");
        }
    }

    #[tokio::test]
    async fn between_tools_has_no_sibling_fields() {
        let body = small_budget_body("claude-sonnet-5-5", None, None).await;
        let obj = body["thinking"].as_object().unwrap();
        assert_eq!(obj.len(), 1, "{obj:?}");
        assert_eq!(obj["type"], "between_tools");
    }

    #[tokio::test]
    async fn effort_above_high_falls_back_to_headroom() {
        let body = small_budget_body("claude-haiku-5-5", None, Some("max")).await;
        assert!(body.get("thinking").is_none());
        assert_eq!(body["max_tokens"], 600 + models::THINKING_HEADROOM);
    }

    #[tokio::test]
    async fn thinking_on_keeps_adaptive_and_adds_headroom() {
        for model in ["claude-haiku-5-5", "claude-sonnet-5-5", "claude-opus-5-5"] {
            let body = small_budget_body(model, Some(ThinkingMode::On), None).await;
            assert!(body.get("thinking").is_none(), "{model}");
            assert_eq!(
                body["max_tokens"],
                600 + models::THINKING_HEADROOM,
                "{model}"
            );
        }
    }

    #[tokio::test]
    async fn thinking_auto_is_unchanged_and_old_models_ignore_on() {
        let body = small_budget_body("claude-sonnet-5-5", Some(ThinkingMode::Auto), None).await;
        assert!(body.get("thinking").is_none());
        assert_eq!(body["max_tokens"], 600);
        let body = small_budget_body("claude-sonnet-4-6", Some(ThinkingMode::On), None).await;
        assert!(body.get("thinking").is_none());
        assert_eq!(body["max_tokens"], 600);
    }

    #[tokio::test]
    async fn refusal_and_truncation_are_counted() {
        let server = MockServer::start().await;
        let mut body = make_success_body("", "claude-haiku-5-5");
        body["stop_reason"] = "refusal".into();
        mock_ok(&server, body).await;
        let p = provider_with_base_url(&server.uri());
        p.complete(req("hi")).await.unwrap_err();
        let u = p.usage();
        assert_eq!((u.refused_calls, u.truncated_calls), (1, 0));
    }

    #[tokio::test]
    async fn refusal_is_an_error() {
        let server = MockServer::start().await;
        let mut body = make_success_body("", "claude-sonnet-5-5");
        body["stop_reason"] = "refusal".into();
        mock_ok(&server, body).await;
        let p = provider_with_base_url(&server.uri());
        let err = p.complete(req("hi")).await.unwrap_err();
        assert!(matches!(err, LlmError::Refused { .. }), "{err}");
    }

    // ---- Models API: "latest" resolution and staleness ----

    fn model_json(id: &str, created: &str) -> serde_json::Value {
        serde_json::json!({"type": "model", "id": id, "display_name": id, "created_at": created})
    }

    /// Two pages: the newest sonnet is on page 2.
    async fn mock_models(server: &MockServer, with_newer_sonnet: bool) {
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("x-api-key", "test-key"))
            .and(header("anthropic-version", ANTHROPIC_VERSION))
            .and(wiremock::matchers::query_param_is_missing("after_id"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    model_json("claude-sonnet-4-5", "2025-09-29T00:00:00Z"),
                    model_json("claude-haiku-5-5", "2026-06-01T00:00:00Z"),
                    model_json("claude-opus-5-5", "2026-06-01T00:00:00Z"),
                    model_json("not-claude", "2030-01-01T00:00:00Z"),
                ],
                "has_more": true, "last_id": "claude-opus-5-5"
            })))
            .mount(server)
            .await;
        let mut page2 = vec![model_json("claude-sonnet-5-5", "2026-06-01T00:00:00Z")];
        if with_newer_sonnet {
            page2.push(model_json("claude-sonnet-5-6", "2026-09-01T00:00:00Z"));
        }
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(wiremock::matchers::query_param(
                "after_id",
                "claude-opus-5-5",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": page2, "has_more": false, "last_id": null
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn latest_resolves_across_pages_by_family_and_created_at() {
        let server = MockServer::start().await;
        mock_models(&server, true).await;
        let p = provider_with_base_url(&server.uri());
        let resolved = models::resolve_tier_models(&p, ["latest", "latest", "claude-opus-5-5"])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            resolved,
            ["claude-haiku-5-5", "claude-sonnet-5-6", "claude-opus-5-5"]
        );
        let gets = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "GET")
            .count();
        assert_eq!(gets, 2, "one paginated listing, not one per tier");
    }

    #[tokio::test]
    async fn latest_fails_fast_on_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(401).set_body_json(make_error_body("bad key")))
            .mount(&server)
            .await;
        let p = provider_with_base_url(&server.uri());
        let err = models::resolve_tier_models(&p, ["latest", models::SONNET, models::OPUS])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("latest"), "{err}");
        assert!(err.to_string().contains("bad key"), "{err}");
    }

    #[tokio::test]
    async fn latest_fails_when_family_has_no_match() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [model_json("claude-haiku-5-5", "2026-06-01T00:00:00Z")],
                "has_more": false
            })))
            .mount(&server)
            .await;
        let p = provider_with_base_url(&server.uri());
        assert!(
            models::resolve_tier_models(&p, [models::HAIKU, "latest", models::OPUS])
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn pinned_models_never_fail_on_models_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let p = provider_with_base_url(&server.uri());
        let out = models::resolve_tier_models(&p, [models::HAIKU, models::SONNET, models::OPUS])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out, [models::HAIKU, models::SONNET, models::OPUS]);
    }

    #[tokio::test]
    async fn staleness_fires_only_when_newer_model_listed() {
        for (newer, expect) in [(true, Some("claude-sonnet-5-6")), (false, None)] {
            let server = MockServer::start().await;
            mock_models(&server, newer).await;
            let p = provider_with_base_url(&server.uri());
            let listed = p.list_models().await.unwrap().unwrap();
            let found = models::newer_than(models::SONNET, models::Family::Sonnet, &listed)
                .map(|m| m.id.as_str());
            assert_eq!(found, expect);
            // Pinned ids come back unchanged either way.
            let out =
                models::resolve_tier_models(&p, [models::HAIKU, models::SONNET, models::OPUS])
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(out[1], models::SONNET);
        }
    }

    #[tokio::test]
    async fn single_model_resolution_latest_and_pinned() {
        // Default ("latest") resolves to the newest haiku; paginated: 2 requests.
        let server = MockServer::start().await;
        mock_models(&server, true).await;
        let p = provider_with_base_url(&server.uri());
        let id = models::resolve_single_model(&p, "latest").await.unwrap();
        assert_eq!(id.as_deref(), Some("claude-haiku-5-5"));
        assert_eq!(server.received_requests().await.unwrap().len(), 2);

        // Pinned: staleness check only, nothing to swap in.
        let id = models::resolve_single_model(&p, models::SONNET)
            .await
            .unwrap();
        assert_eq!(id, None);

        // Models API failure: pinned never fails, "latest" fails loudly.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(401).set_body_json(make_error_body("bad key")))
            .mount(&server)
            .await;
        let p = provider_with_base_url(&server.uri());
        assert_eq!(
            models::resolve_single_model(&p, models::SONNET)
                .await
                .unwrap(),
            None
        );
        let err = models::resolve_single_model(&p, "latest")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("latest"), "{err}");

        // Providers without a Models API are skipped.
        let dry = crate::DryRunProvider::new();
        assert_eq!(
            models::resolve_single_model(&dry, "latest").await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn unresolved_latest_is_never_sent() {
        let server = MockServer::start().await;
        let p = AnthropicApiProvider::new("k".into(), None, Some(server.uri()));
        let err = p.complete(req("hi")).await.unwrap_err();
        assert!(err.to_string().contains("not resolved"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn default_tiers_call_resolver_and_pinned_tier_does_not_resolve() {
        let server = MockServer::start().await;
        mock_models(&server, true).await;
        let p = provider_with_base_url(&server.uri());
        // Defaults are all "latest": the Models API is consulted.
        let out = models::resolve_tier_models(&p, ["latest", "latest", "latest"])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            out,
            ["claude-haiku-5-5", "claude-sonnet-5-6", "claude-opus-5-5"]
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
        // A pinned tier comes back untouched (older pin, newer model exists).
        let out = models::resolve_tier_models(&p, ["latest", "claude-sonnet-4-5", "latest"])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out[1], "claude-sonnet-4-5");
    }

    #[tokio::test]
    async fn non_anthropic_provider_skips_resolution() {
        let dry = crate::DryRunProvider::new();
        assert!(
            models::resolve_tier_models(&dry, ["latest", "latest", "latest"])
                .await
                .unwrap()
                .is_none()
        );
    }

    /// Tokens reserved while one `max_tokens=600` call is in flight.
    async fn reserved_while_in_flight(model: &str, sent_max_tokens: u32) -> (u64, u64) {
        use crate::budget::EstimatorKey;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(make_success_body("ok", model))
                    .set_delay(Duration::from_millis(600)),
            )
            .mount(&server)
            .await;
        let p = provider_with_base_url(&server.uri()).with_model(model);
        let mut r = req("hi");
        r.max_tokens = Some(600);
        let family = model_family_of(model);
        let key = EstimatorKey::new(r.kind.clone(), r.pass.clone());
        // Computed up front: completing the call teaches the estimator.
        let expected = p.budget.estimator().estimate(&key, "hi", sent_max_tokens);
        let observe = async {
            tokio::time::sleep(Duration::from_millis(250)).await;
            p.budget.inflight_tokens(family)
        };
        let (_, reserved) = tokio::join!(p.complete(r), observe);
        let est = |max| p.budget.estimator().estimate(&key, "hi", max);
        let expected =
            est(600 + models::thinking_plan(model, ThinkingMode::default(), None).headroom);
        (reserved, expected)
    }

    #[tokio::test]
    async fn reservation_uses_the_sent_max_tokens() {
        let (reserved, expected) =
            reserved_while_in_flight("claude-opus-5-5", 600 + models::THINKING_HEADROOM).await;
        assert_eq!(reserved, expected);
        // Haiku sends 600 as-is; Opus's headroom must reserve more.
        let (haiku, haiku_expected) = reserved_while_in_flight("claude-haiku-5-5", 600).await;
        assert_eq!(haiku, haiku_expected);
        assert!(reserved > haiku, "opus {reserved} vs haiku {haiku}");
    }

    #[tokio::test]
    async fn failed_calls_are_counted_separately() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_json(
                serde_json::json!({"type":"error","error":{"type":"invalid_request_error","message":"bad"}}),
            ))
            .mount(&server)
            .await;
        let p = provider_with_base_url(&server.uri());
        p.complete(req("hi")).await.unwrap_err();
        let u = p.usage();
        assert!(u.tracks_outcomes);
        assert_eq!((u.calls, u.failed_calls), (0, 1));
    }
}
