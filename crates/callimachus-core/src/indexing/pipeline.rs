//! Indexing pipeline orchestrator.
//!
//! [`IndexPipeline`] owns a corpus, a storage backend, an adapter, and an LLM
//! provider.  Calling [`IndexPipeline::run`] executes a sequence of passes in
//! order, each pass enriching the index with pre-built understanding:
//!
//! | # | Pass | LLM | What it does |
//! |---|------|-----|--------------|
//! | 0 | [`Pass::History`] | No | Compares current source state against the last-indexed-version anchor; produces a [`ChangeManifest`] that downstream passes use to skip unchanged files. |
//! | 1 | [`Pass::Chunk`] | No | Walks the source and emits [`Chunk`](crate::types::Chunk) records with location URIs. |
//! | 2 | [`Pass::Structure`] | No | Parser-driven entity and edge extraction (tree-sitter for code, section hierarchy for books/wikis). |
//! | 3 | [`Pass::Semantic`] | Yes | LLM-powered entity and edge extraction over chunk content. |
//! | 4 | [`Pass::Aliases`] | Yes | Merges entity name variants into canonical entities. |
//! | 5 | [`Pass::Summarize`] | Yes | Bottom-up LLM summarization: function → file → corpus for code; scene → chapter → corpus for books. |
//! | 6 | [`Pass::Purpose`] | Yes | Asks the LLM why each entity exists; stores an `entity_purpose` row. |
//! | 7 | [`Pass::Contract`] | Yes | Static signals (is_public, is_fallible, …) plus LLM-inferred assumptions, risks, and caller notes; stores an `entity_contract` row. |
//! | 8 | [`Pass::Theme`] | Yes | Corpus-level architectural invariants. Runs by default; Embed is the remaining opt-in pass. |
//!
//! Passes are epistemically ordered: each depends on the outputs of earlier
//! passes.  They can be run individually with `calli index --pass <name>` or
//! skipped by omitting them from [`IndexOptions::passes`].
//!
//! [`ChangeManifest`]: crate::indexing::change_manifest::ChangeManifest

use std::sync::Arc;

use callimachus_llm::{EmbeddingProvider, LlmProvider, StableSamplingProvider};

use crate::{
    adapter::SourceAdapter,
    error::Result,
    indexing::{
        change_manifest::ChangeManifest,
        entity_filter::EntityFilter,
        model_tier::TierConfig,
        run_caps::{CapState, CappedProvider, RunCaps},
    },
    storage::{StorageBackend, VirtualHead, run_log, run_log::EstimateRecord},
    types::{Corpus, Entity, Pass, RunStatus},
};

// ── IndexMode ─────────────────────────────────────────────────────────────────

/// Controls how artifact writes are routed during an indexing run.
///
/// In normal use the mode is `Head` and artifacts are written to the head
/// tables as today.  The `HistoryBackfill` variant is set by
/// [`walk_history_backward`](crate::indexing::history_walk::walk_history_backward)
/// so that the pipeline runner skips head writes and the per-run storage
/// wrapper (created by the walker) routes every upsert to `*_history` tables
/// instead.
///
/// This field lives on [`IndexOptions`] so every pass can read it and any
/// future mode-aware logic has an explicit signal.
///
/// The wrapper itself (see `storage::backfill::BackfillStorageWrapper`) is
/// what actually enforces the routing — `IndexMode` is the declarative marker.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum IndexMode {
    /// Default: writes go to head tables, snapshot helpers fire on version change.
    #[default]
    Head,
    /// Backward backfill: the pipeline is running against a past commit.
    /// A `BackfillStorageWrapper` wrapping the real backend is passed as `db`
    /// to the pipeline, so upserts are automatically redirected to history tables.
    HistoryBackfill,
}

// ── ReadView ──────────────────────────────────────────────────────────────────

/// Alternate entity-read layer for historical backfill.
///
/// When [`IndexOptions::read_view`] is `Some`, passes that query entities
/// should read through this layer rather than the live head tables.
///
/// The `Virtual` variant wraps a [`VirtualHead`] that filters `*_history` and
/// head tables to rows with `derived_at_sha = target_sha`.
#[derive(Debug)]
pub enum ReadView {
    /// Read entities as they were at `target_sha`.
    Virtual(VirtualHead),
}

impl ReadView {
    /// List entities at the target version.
    pub fn entity_list(&self) -> Result<Vec<Entity>> {
        match self {
            ReadView::Virtual(vh) => vh.entity_list(),
        }
    }

    /// Count entities at the target version.
    pub fn entity_count(&self) -> Result<u64> {
        match self {
            ReadView::Virtual(vh) => vh.entity_count(),
        }
    }

    /// Find entities by name fragment at the target version.
    pub fn entity_find_by_name(&self, name: &str) -> Result<Vec<Entity>> {
        match self {
            ReadView::Virtual(vh) => vh.entity_find_by_name(name),
        }
    }
}

use super::{
    aliases_pass, cascade, chunk_pass, contract_pass, embed_pass, estimate, history_pass,
    purpose_pass, semantic_pass, structure_pass, summarize_pass, theme_pass,
};

/// Run-log rows read when calibrating an estimate.
const CALIBRATION_RUN_WINDOW: usize = 2_000;

/// Which passes the pipeline should execute (default: all except Embed).
///
/// When `passes` omits `Pass::History`, the pipeline treats every source as
/// dirty (synthesises an all-dirty manifest) so that downstream passes
/// behave identically to a pre-Stage-0 run.
#[derive(Debug, Clone)]
pub struct IndexOptions {
    pub passes: Vec<Pass>,
    /// Routing mode for artifact writes.  Defaults to [`IndexMode::Head`].
    /// Set to [`IndexMode::HistoryBackfill`] by
    /// [`walk_history_backward`](crate::indexing::history_walk::walk_history_backward)
    /// so that the pipeline knows it is running against a historical snapshot.
    /// The actual routing is enforced by the `BackfillStorageWrapper`.
    pub mode: IndexMode,
    /// If set, chunk pass skips chunks until this chunk ID is first seen.
    pub from_chunk: Option<String>,
    /// Count but don't write anything.
    pub dry_run: bool,
    /// Max parallel LLM calls for providers that support concurrency.
    pub concurrency: Option<usize>,
    /// Force a full reindex: bypass all "skip if already processed" guards in
    /// every pass so previously-indexed chunks and entities are re-upserted.
    pub full: bool,
    /// If true, disable git-aware file walking in the code adapter.
    pub no_git_filter: bool,
    /// Tier-routing configuration.  When `enabled = false` (default), all
    /// passes use a single provider.  When enabled, the pipeline builds three
    /// provider variants (haiku/sonnet/opus) and the passes route per entity.
    pub tier_config: TierConfig,
    /// Manifest produced by Pass::History.  When None the pipeline uses an
    /// all-dirty sentinel so downstream passes process everything.
    /// Set by the orchestrator after Pass::History runs; callers constructing
    /// IndexOptions for a subset of passes may leave this None.
    pub change_manifest: Option<ChangeManifest>,
    /// Historical read layer for entity queries.  Set by
    /// [`walk_history_backward`](crate::indexing::history_walk::walk_history_backward)
    /// to a [`ReadView::Virtual`] backed by the target commit SHA.
    ///
    /// When `Some`, passes that read entities (theme pass) should query through
    /// this layer instead of the live head tables.  When `None` (the default),
    /// passes read from the head tables as normal.
    pub read_view: Option<Arc<ReadView>>,
    /// Opt-in deterministic sampling.  When `true`, Layer-2 LLM calls are routed
    /// through a `StableSamplingProvider` (temperature 0 + deterministic seed)
    /// so identical inputs yield byte-identical outputs where the provider
    /// supports it.  Default `false` (preserves pre-PR-3 behaviour).
    pub stable_sampling: bool,
    /// Restrict the LLM passes (summarize, purpose, contract) to a subset of
    /// entities. Theme runs only when this is [`EntityFilter::All`].
    pub entity_filter: EntityFilter,
    /// Run-wide caps on LLM calls, input tokens and wall time.
    pub caps: RunCaps,
    /// Render every prompt the LLM passes would send, without sending it and
    /// without writing artifacts or cache entries. The pipeline's provider is
    /// expected to be an `EstimatingProvider`; per-pass totals come back in
    /// [`IndexResult::estimates`].
    pub estimate: bool,
    /// How much of the fact base reaches the summarize, purpose and contract
    /// prompts. `None` applies the default rule: `Full` when the corpus has
    /// any fact or reference link, otherwise no grounding.
    pub grounding: Option<super::grounding::GroundingMode>,
    /// Digest of the entity selection and grounding flags (see
    /// [`super::estimate::selection_digest`]). Recorded on the run log of the
    /// LLM passes, and the key a stored estimate is filed under, so an
    /// estimate and the run it predicted can be shown together.
    pub selection: Option<String>,
}

impl Default for IndexOptions {
    fn default() -> Self {
        Self {
            mode: IndexMode::default(),
            passes: vec![
                Pass::History,
                Pass::Chunk,
                Pass::Structure,
                Pass::Semantic,
                Pass::Aliases,
                Pass::Summarize,
                Pass::Purpose,
                Pass::Contract,
                Pass::Theme,
                // Pass::Embed remains opt-in; wire up when embedding.enabled = true.
                // NOTE: keep in sync with DEFAULT_PASSES in types/pass.rs
                //       (used by parse_passes_list for the "default" token).
            ],
            from_chunk: None,
            dry_run: false,
            concurrency: None,
            full: false,
            no_git_filter: false,
            tier_config: TierConfig::default(),
            change_manifest: None,
            read_view: None,
            stable_sampling: false,
            entity_filter: EntityFilter::All,
            caps: RunCaps::default(),
            estimate: false,
            grounding: None,
            selection: None,
        }
    }
}

/// Validate that each pass in `passes` has its inputs available in head
/// tables for `corpus_id`. Returns the first violation as an error.
///
/// Rules (derived from current head-table state, NOT history mirrors):
/// * `chunk`, `history`, `theme`, `embed` — no prerequisite checks.
/// * `structure`, `summarize` — require `chunk_count > 0` (unless
///   `Pass::Chunk` is also in `passes`, in which case it will provide chunks).
/// * `semantic`, `aliases`, `purpose`, `contract` — require
///   `entity_count > 0` (unless `Pass::Structure` or `Pass::Semantic` is also
///   in `passes`, in which case it will produce entities).
///
/// The function does NOT auto-add missing prerequisites; it errors with a
/// message naming the missing prerequisite pass.
pub fn validate_pass_prerequisites(
    db: &dyn StorageBackend,
    corpus_id: &str,
    passes: &[Pass],
) -> anyhow::Result<()> {
    let has_chunk_pass = passes.contains(&Pass::Chunk);
    let has_entity_producer = passes
        .iter()
        .any(|p| matches!(p, Pass::Structure | Pass::Semantic));

    // structure and summarize require chunks to exist in head, unless
    // Chunk is also being run in this invocation (it will produce them).
    if !has_chunk_pass {
        for pass in passes {
            if matches!(pass, Pass::Structure | Pass::Summarize) {
                if db.chunk_count(corpus_id)? == 0 {
                    anyhow::bail!(
                        "pass '{pass}' requires chunks in head; \
                         run 'chunk' first or include it in --passes"
                    );
                }
                break; // chunk_count is corpus-wide; no need to check again
            }
        }
    }

    // semantic, aliases, purpose, and contract require entities to exist in
    // head, unless Structure or Semantic is also being run in this invocation.
    if !has_entity_producer {
        for pass in passes {
            if matches!(
                pass,
                Pass::Semantic | Pass::Aliases | Pass::Purpose | Pass::Contract
            ) {
                if db.entity_count(corpus_id)? == 0 {
                    anyhow::bail!(
                        "pass '{pass}' requires entities in head; \
                         run 'structure' first or include it in --passes"
                    );
                }
                break; // entity_count is corpus-wide; no need to check again
            }
        }
    }

    Ok(())
}

/// Three provider variants, one per tier.
///
/// When tier routing is disabled, all three point to the same underlying
/// provider (three `Arc::clone`s — cheap).  When enabled, they are built
/// via `AnthropicApiProvider::with_model` and share a connection pool and
/// usage accounting `Arc`.
pub struct TierProviders {
    pub haiku: Arc<dyn LlmProvider>,
    pub sonnet: Arc<dyn LlmProvider>,
    pub opus: Arc<dyn LlmProvider>,
}

/// Build three tier providers from `base`.
///
/// If `tier_config.enabled` is true and `base` supports `with_model_override`
/// (i.e. it is an `AnthropicApiProvider`), produces three variants with the
/// configured model names sharing the same connection pool and usage `Arc`.
///
/// For non-Anthropic providers (DryRun, ClaudeCode), logs a WARN and returns
/// the same provider for all three tiers — indexing still completes correctly,
/// just without tier routing.
pub fn build_tier_providers(base: Arc<dyn LlmProvider>, cfg: &TierConfig) -> TierProviders {
    if !cfg.enabled {
        return TierProviders {
            haiku: Arc::clone(&base),
            sonnet: Arc::clone(&base),
            opus: Arc::clone(&base),
        };
    }

    let haiku_opt = base.with_model_override(&cfg.haiku_model);
    let sonnet_opt = base.with_model_override(&cfg.sonnet_model);
    let opus_opt = base.with_model_override(&cfg.opus_model);

    match (haiku_opt, sonnet_opt, opus_opt) {
        (Some(haiku), Some(sonnet), Some(opus)) => TierProviders {
            haiku,
            sonnet,
            opus,
        },
        _ => {
            tracing::warn!(
                "tier routing is enabled but provider '{}' does not support \
                 with_model_override; falling back to single-provider mode for all tiers",
                base.name()
            );
            TierProviders {
                haiku: Arc::clone(&base),
                sonnet: Arc::clone(&base),
                opus: Arc::clone(&base),
            }
        }
    }
}

/// Aggregate result returned after a pipeline run.
#[derive(Debug, Default)]
pub struct IndexResult {
    pub total_chunks: u64,
    pub total_entities: u64,
    pub total_edges: u64,
    pub cost_usd: f64,
    /// Set when a pass stopped early (e.g. subscription quota exhausted).
    /// Later LLM passes are not started; re-running resumes the work.
    pub stopped_reason: Option<String>,
    pub runs: Vec<run_log::RunRecord>,
    /// Per-pass totals for an `--estimate` run; empty otherwise.
    pub estimates: Vec<PassEstimate>,
    /// Non-LLM passes an `--estimate` run skipped because it writes nothing.
    pub estimate_skipped: Vec<String>,
    /// Successful API responses in this run.
    pub llm_calls: u64,
    /// Calls that failed outright (400, exhausted 429/5xx, transport errors).
    pub failed_calls: u64,
    /// Whether the provider counts outcomes; when false the summary says `n/a`.
    pub tracks_outcomes: bool,
    /// Calls that ended `max_tokens` with no text. Mass truncation shows here.
    pub truncated_calls: u64,
    /// Calls the model refused.
    pub refused_calls: u64,
    /// Models this run used (resolved ids), for the "models in use" line.
    pub models_in_use: Vec<String>,
}

impl IndexResult {
    /// One-line summary of LLM call outcomes, e.g.
    /// `llm calls=120 ok, 0 failed, truncated=0, refused=0`, or
    /// `llm calls=n/a` for providers that don't track outcomes.
    pub fn llm_outcome_line(&self) -> String {
        if !self.tracks_outcomes {
            return "llm calls=n/a (provider does not report outcomes)".to_string();
        }
        format!(
            "llm calls={} ok, {} failed, truncated={}, refused={}",
            self.llm_calls, self.failed_calls, self.truncated_calls, self.refused_calls
        )
    }
}

/// What one LLM pass would cost, measured from the provider's estimated usage.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PassEstimate {
    pub pass: String,
    /// The model the estimate is for (the run log's `provider`).
    pub model: String,
    /// Entities (or chunks) the pass would generate an artifact for.
    pub entities: u64,
    /// Prompts that would actually be sent (cache hits and reuse excluded).
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Input tokens from prompt size alone, before per-call overhead and
    /// calibration.
    pub raw_input_tokens: u64,
    /// Recorded calls the token figures were calibrated from; `None`:
    /// uncalibrated (defaults).
    pub calibrated_from: Option<u64>,
}

fn is_llm_pass(pass: &Pass) -> bool {
    matches!(
        pass,
        Pass::Summarize | Pass::Purpose | Pass::Contract | Pass::Theme
    )
}

/// Resolve `"latest"` model ids (and check pinned ones for staleness) for a run.
///
/// Rewrites `opts.tier_config` with concrete ids and returns the base provider
/// pinned to the resolved model. Every entry point that builds an Anthropic
/// provider (`index`, `reindex`, `watch`, ...) must call this before making LLM
/// calls; the provider rejects an unresolved `"latest"`. Skipped (no network)
/// for dry-run/estimate runs and providers without a Models API.
pub async fn resolve_run_models(
    llm: &Arc<dyn LlmProvider>,
    opts: &mut IndexOptions,
) -> anyhow::Result<Arc<dyn LlmProvider>> {
    let mut base_llm = Arc::clone(llm);
    if opts.dry_run || opts.estimate {
        return Ok(base_llm);
    }
    if opts.tier_config.enabled {
        let cfg = &opts.tier_config;
        let resolved = callimachus_llm::models::resolve_tier_models(
            llm.as_ref(),
            [&cfg.haiku_model, &cfg.sonnet_model, &cfg.opus_model],
        )
        .await?;
        if let Some([haiku, sonnet, opus]) = resolved {
            // The base provider (used for untiered calls) defaults to
            // "latest" too: pin it to the resolved Haiku.
            if llm.name() == callimachus_llm::models::LATEST {
                base_llm = llm.with_model_override(&haiku).unwrap_or(base_llm);
            }
            opts.tier_config.haiku_model = haiku;
            opts.tier_config.sonnet_model = sonnet;
            opts.tier_config.opus_model = opus;
        }
    } else if let Some(id) =
        // Single-model run: every call goes to the base provider's model, so
        // that is the one to check for staleness.
        callimachus_llm::models::resolve_single_model(llm.as_ref(), llm.name())
                .await?
    {
        base_llm = llm
            .with_model_override(&id)
            .ok_or_else(|| anyhow::anyhow!("provider cannot switch to resolved model {id}"))?;
    }
    Ok(base_llm)
}

/// The orchestrator.  Runs each requested pass in order, recording a run-log
/// entry per pass.
pub struct IndexPipeline {
    pub db: Arc<dyn StorageBackend>,
    pub adapter: Arc<dyn SourceAdapter>,
    pub llm: Arc<dyn LlmProvider>,
    /// Optional embedding provider. When `None`, the embed pass is a no-op.
    /// Possessing an `EmbeddingProvider` is the capability — no separate
    /// `supports_embeddings()` check is needed.
    pub embedder: Option<Arc<dyn EmbeddingProvider>>,
}

impl IndexPipeline {
    pub async fn run(&self, corpus: &Corpus, opts: IndexOptions) -> anyhow::Result<IndexResult> {
        let mut result = IndexResult::default();

        // Resolve `"latest"` tier models once (and check pinned ones for
        // staleness) before building providers.
        let mut opts = opts;
        let mut base_llm = resolve_run_models(&self.llm, &mut opts).await?;
        if !opts.estimate {
            // Tally what an estimate would have predicted next to what the run
            // really uses, so the run log can calibrate the next estimate.
            base_llm = callimachus_llm::TallyProvider::wrap(base_llm);
        }
        let usage_at_start = base_llm.usage();
        if !opts.dry_run && !opts.estimate && opts.passes.iter().any(is_llm_pass) {
            let models = if opts.tier_config.enabled {
                vec![
                    opts.tier_config.haiku_model.clone(),
                    opts.tier_config.sonnet_model.clone(),
                    opts.tier_config.opus_model.clone(),
                ]
            } else {
                vec![base_llm.name().to_string()]
            };
            // WARN: the CLI's default log level is `warn`, so INFO is invisible.
            tracing::warn!("[pipeline] models in use: {}", models.join(", "));
            result.models_in_use = models;
        }

        // Build tier providers once for the whole run.
        let mut tiers = build_tier_providers(Arc::clone(&base_llm), &opts.tier_config);

        // Opt-in deterministic sampling: wrap each tier so every Layer-2 LLM
        // call is pinned to temperature 0 + a deterministic seed.  Default-off,
        // so this is a no-op for existing callers.
        // Note: Voyage embeddings are deterministic for a fixed model, so
        // stable-sampling wrapping is a no-op for the embedder and is omitted.
        let embedder = self.embedder.clone();
        if opts.stable_sampling {
            tracing::info!(
                "[pipeline] stable-sampling: ENABLED (temperature=0, deterministic seed)"
            );
            tiers.haiku = StableSamplingProvider::wrap(tiers.haiku);
            tiers.sonnet = StableSamplingProvider::wrap(tiers.sonnet);
            tiers.opus = StableSamplingProvider::wrap(tiers.opus);
        }

        // Run caps wrap outermost and share one state across every tier and
        // pass. Nothing is sent in an estimate run, so caps do not apply.
        let mut llm = Arc::clone(&base_llm);
        if opts.caps.is_set() && !opts.estimate {
            let state = CapState::new(opts.caps.clone());
            tiers.haiku = CappedProvider::wrap(tiers.haiku, &state);
            tiers.sonnet = CappedProvider::wrap(tiers.sonnet, &state);
            tiers.opus = CappedProvider::wrap(tiers.opus, &state);
            llm = CappedProvider::wrap(llm, &state);
        }

        // ── Run-time visibility: log the resolved provider + tier + concurrency
        // configuration so it's obvious from the log how this run is wired.
        let uses_budget = tiers.haiku.budget().is_some();
        let provider_kind = if uses_budget {
            "Anthropic API"
        } else {
            "Claude Code CLI subprocess (no API key in config — auto-detected)"
        };
        tracing::info!(
            "[pipeline] provider = {provider_kind}  base_model = {}",
            base_llm.name()
        );
        if opts.tier_config.enabled {
            tracing::info!(
                "[pipeline] tier routing: ENABLED  haiku={}  sonnet={}  opus={}",
                opts.tier_config.haiku_model,
                opts.tier_config.sonnet_model,
                opts.tier_config.opus_model
            );
        } else {
            tracing::info!(
                "[pipeline] tier routing: DISABLED  all entities → {}",
                base_llm.name()
            );
        }
        tracing::info!(
            "[pipeline] concurrency cap (semaphore) = {}  budget admission = {}",
            opts.concurrency
                .map(|n| n.to_string())
                .unwrap_or_else(|| "64 (default)".to_string()),
            if uses_budget {
                "ACTIVE (TokenBudget)"
            } else {
                "n/a (claude CLI path)"
            }
        );

        // ── Run-time visibility: log the resolved provider + tier + concurrency
        // configuration so it's obvious from the log how this run is wired.
        let uses_budget = tiers.haiku.budget().is_some();
        let provider_kind = if uses_budget {
            "Anthropic API"
        } else {
            "Claude Code CLI subprocess (no API key in config — auto-detected)"
        };
        tracing::info!(
            "[pipeline] provider = {provider_kind}  base_model = {}",
            base_llm.name()
        );
        if opts.tier_config.enabled {
            tracing::info!(
                "[pipeline] tier routing: ENABLED  haiku={}  sonnet={}  opus={}",
                opts.tier_config.haiku_model,
                opts.tier_config.sonnet_model,
                opts.tier_config.opus_model
            );
        } else {
            tracing::info!(
                "[pipeline] tier routing: DISABLED  all entities → {}",
                base_llm.name()
            );
        }
        tracing::info!(
            "[pipeline] concurrency cap (semaphore) = {}  budget admission = {}",
            opts.concurrency
                .map(|n| n.to_string())
                .unwrap_or_else(|| "64 (default)".to_string()),
            if uses_budget {
                "ACTIVE (TokenBudget)"
            } else {
                "n/a (claude CLI path)"
            }
        );

        // Probe rate limits so the token budget is seeded for each model family
        // before the first LLM-heavy pass begins.  Each probe fires a 1-token
        // request which seeds that family's budget from response headers.
        // Failures are logged as warnings and ignored — the budget will seed on
        // the first real request instead.
        //
        // We probe only if any tier provider exposes a budget (i.e. it is an
        // AnthropicApiProvider).  Non-budget providers are no-ops anyway.
        // A run with no LLM pass makes no call, so it does not probe either.
        let runs_llm = opts.passes.iter().any(is_llm_pass);
        if uses_budget && runs_llm {
            tiers.haiku.probe_rate_limits().await;
            tiers.sonnet.probe_rate_limits().await;
            tiers.opus.probe_rate_limits().await;
        }

        // Mark any runs that were interrupted mid-pass as failed so the pipeline
        // starts from a consistent state.
        let abandoned = if opts.estimate {
            0
        } else {
            self.db.run_abandon_stale(&corpus.id)?
        };
        if abandoned > 0 {
            tracing::warn!(
                "marked {abandoned} stale 'running' run(s) as failed for corpus {}",
                corpus.id
            );
        }

        // Build a mutable copy of opts so we can inject the ChangeManifest after
        // Pass::History runs.  If passes don't include History, synthesise an
        // all-dirty manifest so downstream passes process everything.
        let mut opts_local = opts.clone();
        // An estimate never runs History, so it needs the synthetic manifest too.
        if (opts_local.estimate || !opts_local.passes.contains(&Pass::History))
            && opts_local.change_manifest.is_none()
        {
            opts_local.change_manifest = Some(ChangeManifest::all_dirty("synthetic"));
        }

        // Track the final manifest version so we can write it back after success.
        let mut history_version: Option<String> = None;

        // Resuming a run that stopped early (e.g. quota exhaustion): the version
        // anchor was deliberately not advanced, so History reports the same
        // dirty set. Cascade invalidation must not run again or it would wipe
        // the artifacts the stopped run already produced.
        let resuming = !opts_local.full
            && self
                .db
                .run_latest(&corpus.id, 1)?
                .first()
                .is_some_and(|r| r.status == "stopped");

        // An estimate works from what is already indexed and writes nothing.
        if opts_local.estimate
            && (self.db.chunk_count(&corpus.id)? == 0 || self.db.entity_count(&corpus.id)? == 0)
        {
            anyhow::bail!(
                "estimate needs an indexed corpus: run calli index {} --pass chunk,structure first",
                corpus.id
            );
        }

        for pass in &opts_local.passes.clone() {
            // The non-LLM passes write chunks, entities and the anchor, so an
            // estimate skips them.
            if opts_local.estimate && matches!(pass, Pass::History | Pass::Chunk | Pass::Structure)
            {
                tracing::info!("[{pass}] skipped in --estimate (non-LLM pass)");
                result.estimate_skipped.push(pass.to_string());
                continue;
            }
            // An estimate run leaves no trace in the run log, and only the
            // LLM passes that can be rendered without side effects run.
            if opts_local.estimate && matches!(pass, Pass::Semantic | Pass::Aliases | Pass::Embed) {
                tracing::info!("[{pass}] not estimated (skipped in --estimate)");
                continue;
            }
            let run_id = if opts_local.estimate {
                None
            } else {
                Some(
                    self.db
                        .run_start(&corpus.id, &pass.to_string(), Some(base_llm.name()))?,
                )
            };
            let usage_before = base_llm.usage();

            tracing::info!("[{}] starting…", pass);

            let stats = match pass {
                Pass::History => {
                    let (manifest, stats) = history_pass::run(
                        Arc::clone(&self.db),
                        corpus,
                        Arc::clone(&self.adapter),
                        &opts_local,
                    )
                    .await?;
                    // The version anchor is written only after every pass
                    // completes (see the end of this function).
                    history_version = Some(manifest.current_version.clone());
                    opts_local.change_manifest = Some(manifest);

                    // Cascade-invalidate stale artifacts for dirty source files.
                    // This must run before chunk/structure/semantic passes so they
                    // start with a blank slate for the changed files.
                    if let Some(m) = opts_local.change_manifest.as_ref()
                        && !resuming
                        && !opts_local.estimate
                    {
                        cascade::run(Arc::clone(&self.db), corpus, m).await?;
                    }

                    stats
                }
                Pass::Chunk => {
                    chunk_pass::run(
                        Arc::clone(&self.db),
                        corpus,
                        Arc::clone(&self.adapter),
                        &opts_local,
                    )
                    .await?
                }
                Pass::Structure => {
                    structure_pass::run(
                        Arc::clone(&self.db),
                        corpus,
                        Arc::clone(&self.adapter),
                        &opts_local,
                    )
                    .await?
                }
                Pass::Semantic => {
                    semantic_pass::run(
                        Arc::clone(&self.db),
                        corpus,
                        Arc::clone(&self.adapter),
                        Arc::clone(&llm),
                        &opts_local,
                    )
                    .await?
                }
                Pass::Aliases => {
                    aliases_pass::run(
                        Arc::clone(&self.db),
                        corpus,
                        Arc::clone(&self.adapter),
                        Arc::clone(&llm),
                        &opts_local,
                    )
                    .await?
                }
                Pass::Summarize => {
                    summarize_pass::run(
                        Arc::clone(&self.db),
                        corpus,
                        Arc::clone(&self.adapter),
                        Arc::clone(&tiers.haiku),
                        Arc::clone(&tiers.sonnet),
                        Arc::clone(&tiers.opus),
                        &opts_local,
                    )
                    .await?
                }
                Pass::Embed => {
                    embed_pass::run(self.db.as_ref(), corpus, embedder.clone(), &opts_local).await?
                }
                Pass::Purpose => {
                    purpose_pass::run(
                        Arc::clone(&self.db),
                        corpus,
                        Arc::clone(&self.adapter),
                        Arc::clone(&tiers.haiku),
                        Arc::clone(&tiers.sonnet),
                        Arc::clone(&tiers.opus),
                        &opts_local,
                    )
                    .await?
                }
                Pass::Contract => {
                    contract_pass::run(
                        Arc::clone(&self.db),
                        corpus,
                        Arc::clone(&self.adapter),
                        Arc::clone(&tiers.haiku),
                        Arc::clone(&tiers.sonnet),
                        Arc::clone(&tiers.opus),
                        &opts_local,
                    )
                    .await?
                }
                Pass::Theme => {
                    theme_pass::run(
                        Arc::clone(&self.db),
                        corpus,
                        Arc::clone(&self.adapter),
                        Arc::clone(&llm),
                        &opts_local,
                    )
                    .await?
                }
            };

            let mut stats = stats;
            if run_id.is_some() && is_llm_pass(pass) {
                let used = base_llm.usage();
                stats.tokens_in = Some(used.input_tokens.saturating_sub(usage_before.input_tokens));
                stats.tokens_out = Some(
                    used.output_tokens
                        .saturating_sub(usage_before.output_tokens),
                );
                stats.estimated_input_tokens = Some(
                    used.estimated_input_tokens
                        .saturating_sub(usage_before.estimated_input_tokens),
                );
                if stats.requests_made.is_none() {
                    stats.requests_made = Some(used.calls.saturating_sub(usage_before.calls));
                }
                let billed = used.cost_usd - usage_before.cost_usd;
                if billed > 0.0 {
                    stats.cost_usd = Some(billed);
                }
                let equivalent = used.equivalent_cost_usd - usage_before.equivalent_cost_usd;
                if equivalent > 0.0 {
                    stats.equivalent_cost_usd = Some(equivalent);
                }
                stats.selection = opts_local.selection.clone();
            }
            let run_status = if stats.stopped_reason.is_some() {
                RunStatus::Stopped
            } else {
                RunStatus::Completed
            };
            if let Some(run_id) = &run_id {
                self.db.run_finish(run_id, run_status, &stats)?;
            }
            if opts_local.estimate && is_llm_pass(pass) {
                let used = base_llm.usage();
                let mut estimate = PassEstimate {
                    pass: pass.to_string(),
                    model: base_llm.name().to_string(),
                    entities: stats.processed + stats.failed,
                    calls: used.calls.saturating_sub(usage_before.calls),
                    input_tokens: used.input_tokens.saturating_sub(usage_before.input_tokens),
                    output_tokens: used
                        .output_tokens
                        .saturating_sub(usage_before.output_tokens),
                    raw_input_tokens: used
                        .estimated_input_tokens
                        .saturating_sub(usage_before.estimated_input_tokens),
                    calibrated_from: None,
                };
                let history = self.db.run_latest(&corpus.id, CALIBRATION_RUN_WINDOW)?;
                if let Some(cal) = estimate::calibration(&history, &estimate.pass, &estimate.model)
                {
                    estimate::apply(&mut estimate, &cal);
                }
                if let Some(selection) = &opts_local.selection {
                    self.db.estimate_put(&EstimateRecord {
                        corpus_id: corpus.id.clone(),
                        pass: estimate.pass.clone(),
                        selection: selection.clone(),
                        created_at: chrono::Utc::now().to_rfc3339(),
                        model: estimate.model.clone(),
                        calls: estimate.calls,
                        input_tokens: estimate.input_tokens,
                        output_tokens: estimate.output_tokens,
                        calibrated_from: estimate.calibrated_from,
                    })?;
                }
                result.estimates.push(estimate);
            }

            tracing::info!(
                "[{}] done — processed={} skipped={} failed={}",
                pass,
                stats.processed,
                stats.skipped,
                stats.failed
            );

            // Accumulate cost.
            result.cost_usd += stats.cost_usd.unwrap_or(0.0);

            if let Some(reason) = stats.stopped_reason {
                tracing::warn!("[{pass}] stopped: {reason}; skipping remaining passes");
                result.stopped_reason = Some(reason);
                break;
            }
        }

        // Per-run LLM outcome counters (shared across tier providers).
        let usage_now = base_llm.usage();
        result.llm_calls = usage_now.calls.saturating_sub(usage_at_start.calls);
        result.failed_calls = usage_now
            .failed_calls
            .saturating_sub(usage_at_start.failed_calls);
        result.tracks_outcomes = usage_now.tracks_outcomes;
        result.truncated_calls = usage_now
            .truncated_calls
            .saturating_sub(usage_at_start.truncated_calls);
        result.refused_calls = usage_now
            .refused_calls
            .saturating_sub(usage_at_start.refused_calls);
        if !opts_local.dry_run && !opts_local.estimate && runs_llm {
            if result.truncated_calls > 0 || result.refused_calls > 0 {
                tracing::warn!("[pipeline] run summary: {}", result.llm_outcome_line());
            } else {
                tracing::info!("[pipeline] run summary: {}", result.llm_outcome_line());
            }
        }

        // Tally final counts from DB.
        result.total_chunks = self.db.chunk_count(&corpus.id)?;
        result.total_entities = self.db.entity_count(&corpus.id)?;
        result.total_edges = self.db.edge_count(&corpus.id)?;
        result.runs = self.db.run_latest(&corpus.id, 20)?;

        // Mark the corpus as ready with a last-indexed timestamp.
        if !opts_local.dry_run && !opts_local.estimate {
            let now = chrono::Utc::now().to_rfc3339();
            self.db.corpus_set_last_indexed(&corpus.id, &now)?;

            // Write back the version anchor only after all passes succeed and
            // only when Pass::History was actually run.  Partial failures and
            // early stops (quota) must not advance the anchor so the next run
            // resumes the unfinished work.
            if let Some(version) = history_version
                && result.stopped_reason.is_none()
            {
                self.db
                    .corpus_set_last_indexed_version(&corpus.id, &version)?;
            }
        }

        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use callimachus_llm::DryRunProvider;

    use crate::{
        adapter::{
            DiscoveredSource, EntityMerge, ExtractedSemantic, ExtractedStructure, SourceAdapter,
        },
        storage::{SqliteBackend, StorageBackend},
        types::{Chunk, Corpus, Entity, Location},
    };

    use super::{IndexOptions, IndexPipeline, validate_pass_prerequisites};

    /// Minimal in-memory adapter that produces two chunks from a text string.
    struct FakeAdapter;

    #[async_trait::async_trait]
    impl SourceAdapter for FakeAdapter {
        fn kind(&self) -> &str {
            "fake"
        }
        fn version(&self) -> &str {
            "0.1.0"
        }

        async fn discover(&self, source: &str) -> anyhow::Result<Vec<DiscoveredSource>> {
            Ok(vec![DiscoveredSource {
                path: source.to_string(),
                kind: "text".to_string(),
                meta: serde_json::Value::Null,
            }])
        }

        async fn chunk(&self, source: &DiscoveredSource) -> anyhow::Result<Vec<Chunk>> {
            let corpus_id = "test-corpus";
            Ok(vec![
                Chunk::new(
                    corpus_id.to_string(),
                    None,
                    "chapter".to_string(),
                    Location::new(corpus_id, "ch/1"),
                    format!("Chapter one content from {}", source.path),
                ),
                Chunk::new(
                    corpus_id.to_string(),
                    Some("ch/1".to_string()),
                    "scene".to_string(),
                    Location::new(corpus_id, "ch/1/sc/1"),
                    "Scene one content".to_string(),
                ),
            ])
        }

        async fn extract_structure(&self, _chunk: &Chunk) -> anyhow::Result<ExtractedStructure> {
            Ok(ExtractedStructure {
                parent_path: None,
                child_paths: vec![],
                structural_entities: vec![],
                structural_edges: vec![],
            })
        }

        async fn extract_with_llm(
            &self,
            _chunk: &Chunk,
            _llm: &dyn callimachus_llm::LlmProvider,
        ) -> anyhow::Result<Option<ExtractedSemantic>> {
            Ok(Some(ExtractedSemantic {
                entities: vec![],
                edges: vec![],
                summary_text: None,
            }))
        }

        async fn summarize(
            &self,
            _chunk: &Chunk,
            _llm: &dyn callimachus_llm::LlmProvider,
            _depth: &str,
        ) -> anyhow::Result<Option<String>> {
            Ok(Some("[test summary]".to_string()))
        }

        async fn resolve_aliases(
            &self,
            _entities: &[Entity],
            _llm: &dyn callimachus_llm::LlmProvider,
        ) -> anyhow::Result<Vec<EntityMerge>> {
            Ok(vec![])
        }

        fn format_location(&self, chunk: &Chunk) -> String {
            chunk.location.path.clone()
        }

        fn parse_location(&self, uri: &str) -> anyhow::Result<crate::adapter::LocationRef> {
            Ok(crate::adapter::LocationRef {
                corpus_id: "test-corpus".to_string(),
                path: uri.to_string(),
            })
        }
    }

    fn setup() -> (Arc<dyn StorageBackend>, Corpus) {
        let db = SqliteBackend::open_in_memory().unwrap();
        let corpus = Corpus::new(
            "test-corpus".to_string(),
            "Test Corpus".to_string(),
            "fake".to_string(),
            "/tmp/test.txt".to_string(),
        );
        db.corpus_insert(&corpus).unwrap();
        (Arc::new(db), corpus)
    }

    #[tokio::test]
    async fn all_passes_complete_without_error() {
        let (db, corpus) = setup();
        let pipeline = IndexPipeline {
            db: db.clone(),
            adapter: Arc::new(FakeAdapter),
            llm: Arc::new(DryRunProvider::new()),
            embedder: None,
        };

        let result = pipeline
            .run(&corpus, IndexOptions::default())
            .await
            .unwrap();
        assert!(result.total_chunks > 0, "expected chunks after indexing");
        assert_eq!(
            result.runs.len(),
            9,
            "expected 9 run-log entries (history, chunk, structure, semantic, aliases, summarize, purpose, contract, theme)"
        );
        for run in &result.runs {
            assert_eq!(run.status, "completed");
        }

        // Corpus status should now be 'ready' with a last_indexed_at timestamp.
        let updated = db.corpus_get(&corpus.id).unwrap().unwrap();
        assert_eq!(updated.status.to_string(), "ready");
        assert!(
            updated.last_indexed_at.is_some(),
            "last_indexed_at should be set after pipeline run"
        );
    }

    #[tokio::test]
    async fn chunk_pass_is_idempotent() {
        let (db, corpus) = setup();
        let pipeline = IndexPipeline {
            db: db.clone(),
            adapter: Arc::new(FakeAdapter),
            llm: Arc::new(DryRunProvider::new()),
            embedder: None,
        };

        let opts_chunk_only = IndexOptions {
            passes: vec![crate::types::Pass::Chunk],
            ..Default::default()
        };

        // First run: process chunks.
        let r1 = pipeline
            .run(&corpus, opts_chunk_only.clone())
            .await
            .unwrap();
        let processed_first = db.chunk_count(&corpus.id).unwrap();

        // Second run: all chunks should be skipped.
        let r2 = pipeline.run(&corpus, opts_chunk_only).await.unwrap();
        let processed_second = db.chunk_count(&corpus.id).unwrap();

        assert_eq!(
            processed_first, processed_second,
            "chunk count should not change on re-run"
        );
        assert_eq!(r1.total_chunks, r2.total_chunks);
    }

    #[tokio::test]
    async fn dry_run_writes_no_chunks() {
        let (db, corpus) = setup();
        let pipeline = IndexPipeline {
            db: db.clone(),
            adapter: Arc::new(FakeAdapter),
            llm: Arc::new(DryRunProvider::new()),
            embedder: None,
        };

        let opts = IndexOptions {
            passes: vec![crate::types::Pass::Chunk],
            dry_run: true,
            ..Default::default()
        };
        pipeline.run(&corpus, opts).await.unwrap();

        let count = db.chunk_count(&corpus.id).unwrap();
        assert_eq!(count, 0, "dry-run should not write chunks");
    }

    /// The model check runs in the default (tiering disabled) configuration:
    /// the base provider's model is validated before any pass starts. A
    /// `"latest"` base model is resolved via the Models API, and a failed
    /// resolution fails the run loudly (here: connection refused on a local
    /// port, so no real network is touched).
    #[tokio::test]
    async fn single_model_run_checks_the_base_model() {
        let (db, corpus) = setup();
        let pipeline = IndexPipeline {
            db: db.clone(),
            adapter: Arc::new(FakeAdapter),
            llm: Arc::new(callimachus_llm::AnthropicApiProvider::new(
                "test-key".to_string(),
                None,
                Some("http://127.0.0.1:1/v1/messages".to_string()),
            )),
            embedder: None,
        };
        let opts = IndexOptions {
            passes: vec![crate::types::Pass::Chunk],
            ..Default::default()
        };
        assert!(!opts.tier_config.enabled);
        let err = pipeline.run(&corpus, opts).await.unwrap_err();
        assert!(
            err.to_string().contains("cannot resolve \"latest\""),
            "{err}"
        );
    }

    /// When tier routing is enabled and the base provider supports
    /// `with_model_override`, `build_tier_providers` returns three distinct
    /// variants — each using the model name from the tier config.
    #[test]
    fn tier_routing_uses_correct_provider_per_tier() {
        use callimachus_llm::{AnthropicApiProvider, LlmProvider};

        use crate::indexing::model_tier::TierConfig;

        use super::build_tier_providers;

        let cfg = TierConfig {
            enabled: true,
            haiku_model: "haiku-test".to_string(),
            sonnet_model: "sonnet-test".to_string(),
            opus_model: "opus-test".to_string(),
            ..TierConfig::default()
        };

        // AnthropicApiProvider supports with_model_override.
        let base: Arc<dyn LlmProvider> = Arc::new(AnthropicApiProvider::new(
            "test-key".to_string(),
            Some("sonnet-test".to_string()),
            None,
        ));

        let tiers = build_tier_providers(Arc::clone(&base), &cfg);

        assert_eq!(tiers.haiku.name(), "haiku-test");
        assert_eq!(tiers.sonnet.name(), "sonnet-test");
        assert_eq!(tiers.opus.name(), "opus-test");
    }

    /// When tier routing is enabled but the provider does not support
    /// `with_model_override` (e.g. DryRunProvider), `build_tier_providers`
    /// falls back gracefully — all three tiers use the base provider's name.
    #[test]
    fn tier_routing_falls_back_for_provider_without_override() {
        use callimachus_llm::LlmProvider;

        use crate::indexing::model_tier::TierConfig;

        use super::build_tier_providers;

        let cfg = TierConfig {
            enabled: true,
            ..TierConfig::default()
        };

        // DryRunProvider returns None from with_model_override.
        let base: Arc<dyn LlmProvider> = Arc::new(DryRunProvider::new());
        let tiers = build_tier_providers(Arc::clone(&base), &cfg);

        // All three should fall back to the base provider's name.
        assert_eq!(tiers.haiku.name(), "dry-run");
        assert_eq!(tiers.sonnet.name(), "dry-run");
        assert_eq!(tiers.opus.name(), "dry-run");
    }

    /// Verifies that running the pipeline with explicit `concurrency = Some(N)`
    /// produces identical processed/skipped/failed counts to `concurrency = None`
    /// (which defaults to 4 for DryRun providers).
    ///
    /// Since DryRun instantly returns without LLM work, both paths exercise the
    /// same per-entity logic; what changes is only how many entities run concurrently.
    #[tokio::test]
    async fn concurrent_run_matches_sequential_counts() {
        let (db, corpus) = setup();
        let pipeline = IndexPipeline {
            db: db.clone(),
            adapter: Arc::new(FakeAdapter),
            llm: Arc::new(DryRunProvider::new()),
            embedder: None,
        };

        // Run with default concurrency (None → 4).
        let r1 = pipeline
            .run(&corpus, IndexOptions::default())
            .await
            .unwrap();

        // Reset corpus and re-run with concurrency = 1 (effectively sequential).
        // We use a fresh in-memory DB to get a clean slate.
        let (db2, corpus2) = setup();
        let pipeline2 = IndexPipeline {
            db: db2.clone(),
            adapter: Arc::new(FakeAdapter),
            llm: Arc::new(DryRunProvider::new()),
            embedder: None,
        };
        let r2 = pipeline2
            .run(
                &corpus2,
                IndexOptions {
                    concurrency: Some(1),
                    ..IndexOptions::default()
                },
            )
            .await
            .unwrap();

        // Entity and chunk counts must be identical regardless of concurrency.
        assert_eq!(
            r1.total_chunks, r2.total_chunks,
            "chunk counts should match"
        );
        assert_eq!(
            r1.total_entities, r2.total_entities,
            "entity counts should match"
        );
        assert_eq!(r1.total_edges, r2.total_edges, "edge counts should match");

        // Run counts should be equal.
        assert_eq!(r1.runs.len(), r2.runs.len(), "run counts should match");

        // All runs should complete successfully in both cases.
        for run in r1.runs.iter().chain(r2.runs.iter()) {
            assert_eq!(
                run.status, "completed",
                "all runs should be completed; got {:?}",
                run
            );
        }
    }

    /// DryRun pipeline with concurrency = None (uses default 4).
    #[tokio::test]
    async fn pipeline_runs_with_default_concurrency() {
        let (db, corpus) = setup();
        let pipeline = IndexPipeline {
            db,
            adapter: Arc::new(FakeAdapter),
            llm: Arc::new(DryRunProvider::new()),
            embedder: None,
        };

        let result = pipeline
            .run(
                &corpus,
                IndexOptions {
                    concurrency: None,
                    ..IndexOptions::default()
                },
            )
            .await
            .unwrap();

        for run in &result.runs {
            assert_eq!(run.status, "completed");
        }
    }

    // ── validate_pass_prerequisites ───────────────────────────────────────────

    /// `purpose` against an empty corpus (no entities) → error.
    #[test]
    fn purpose_without_entities_errors() {
        let (db, corpus) = setup();
        let passes = vec![crate::types::Pass::Purpose];
        let err = validate_pass_prerequisites(db.as_ref(), &corpus.id, &passes).unwrap_err();
        assert!(
            err.to_string().contains("purpose"),
            "error should mention pass name; got: {err}"
        );
        assert!(
            err.to_string().contains("entities"),
            "error should mention 'entities'; got: {err}"
        );
    }

    /// `purpose` against a corpus that already has entities → ok.
    #[test]
    fn purpose_with_entities_ok() {
        let (db, corpus) = setup();
        // Insert an entity directly so entity_count > 0 without needing LLM.
        let entity = crate::types::Entity::new(
            "ent-1".to_string(),
            corpus.id.clone(),
            "TestEntity".to_string(),
            "function".to_string(),
        );
        db.entity_upsert(&entity).unwrap();

        // Now validate purpose — entity_count > 0 so it should pass.
        let passes = vec![crate::types::Pass::Purpose];
        validate_pass_prerequisites(db.as_ref(), &corpus.id, &passes)
            .expect("purpose should be valid when entities exist");
    }

    /// `chunk` has no prerequisites — validation always passes.
    #[test]
    fn chunk_no_prerequisites() {
        let (db, corpus) = setup();
        let passes = vec![crate::types::Pass::Chunk];
        validate_pass_prerequisites(db.as_ref(), &corpus.id, &passes)
            .expect("chunk has no prerequisites; should always pass");
    }
}
