use std::sync::Arc;

use callimachus_llm::{LlmError, LlmProvider, model_tier};
use futures::StreamExt;
use uuid::Uuid;

use std::collections::HashMap;

use crate::{
    adapter::SourceAdapter,
    indexing::model_tier::{ModelTier, ModelTierRouter, TierConfig},
    storage::{StorageBackend, run_log::PassStats},
    types::provenance::Provenance,
    types::{Corpus, Entity, EntityBlock, EntityPurpose, Layer2CacheKey},
};

use super::{
    change_manifest::file_path_from_uri,
    file_shape,
    grounding::{GroundingContext, GroundingMode},
    layer2_cache,
    pipeline::IndexOptions,
    quota::QuotaGate,
};

const MAX_RETRIES: u32 = 8;

/// Kinds of entities for which we extract purpose.
const PURPOSE_KINDS: &[&str] = &["function", "method", "class", "interface", "module"];

// ─── Per-entity outcome ───────────────────────────────────────────────────────

struct ExtractedPurpose {
    tier: ModelTier,
    /// An artifact existed but was made with a different grounding.
    restaled: bool,
    purpose: EntityPurpose,
    blocks: Vec<BlockData>,
    edges: Vec<crate::types::Edge>,
    block_entities: Vec<Entity>,
}

/// Result of processing one entity in the concurrent phase.
enum PurposeOutcome {
    Skip,
    Failed(String),
    /// Quota exhausted: carries the `stopped_reason` string.
    QuotaStop(String),
    /// Not started because the quota gate had already tripped.
    NotStarted,
    Extracted(Box<ExtractedPurpose>),
}

struct BlockData {
    entity_block: EntityBlock,
}

// ─── Main pass ────────────────────────────────────────────────────────────────

pub async fn run(
    db: Arc<dyn StorageBackend>,
    corpus: &Corpus,
    adapter: Arc<dyn SourceAdapter>,
    llm_haiku: Arc<dyn LlmProvider>,
    llm_sonnet: Arc<dyn LlmProvider>,
    llm_opus: Arc<dyn LlmProvider>,
    opts: &IndexOptions,
) -> anyhow::Result<PassStats> {
    let mut stats = PassStats::default();
    // Keep tier_config for owned clone inside closures.
    let tier_config = opts.tier_config.clone();
    let mut tier_counts = [0u64; 3]; // [haiku, sonnet, opus]

    if opts.dry_run {
        return Ok(stats);
    }

    // Determine concurrency width.
    let concurrency = opts.concurrency.unwrap_or(64);

    let filter = opts
        .entity_filter
        .clone()
        .resolved(&corpus.id, db.as_ref())?;
    let all_entities = db.entity_list(&corpus.id)?;
    // Authoritative file-shape map for cache keys, computed from live entity
    // state (covers entities created by the semantic pass, not only structural).
    let file_shapes = file_shape::file_shapes_by_uri(&all_entities);
    let grounding = GroundingContext::load(
        Arc::clone(&db),
        corpus,
        Arc::clone(&adapter),
        opts.grounding,
    )?;
    let grounded = grounding.mode != GroundingMode::None;
    let candidates: Vec<Entity> = all_entities
        .into_iter()
        .filter(|e| PURPOSE_KINDS.contains(&e.kind.as_str()))
        .filter(|e| filter.matches(e, db.as_ref()))
        .filter(|e| {
            // Dirty files, plus any entity with no output yet (e.g. left over
            // from a run that stopped on quota), regardless of dirty state.
            // With grounding on, every entity stays: a changed fact makes an
            // entity stale without touching its file, and `process_entity`
            // skips the ones whose grounding is unchanged.
            grounded
                || opts
                    .change_manifest
                    .as_ref()
                    .map(|m| {
                        e.first_location
                            .as_ref()
                            .map(|loc| m.is_dirty(file_path_from_uri(&loc.uri())))
                            .unwrap_or(true)
                    })
                    .unwrap_or(true)
                || db.purpose_get(&corpus.id, &e.id).ok().flatten().is_none()
        })
        .collect();
    let total = candidates.len() as u64;

    // ── Concurrent phase: read-only + LLM ────────────────────────────────────

    let current_version = opts
        .change_manifest
        .as_ref()
        .map(|m| m.current_version.clone());

    let ctx = Arc::new(PassContext {
        grounding,
        db: Arc::clone(&db),
        corpus_id: corpus.id.clone(),
        adapter: Arc::clone(&adapter),
        llm_haiku: Arc::clone(&llm_haiku),
        llm_sonnet: Arc::clone(&llm_sonnet),
        llm_opus: Arc::clone(&llm_opus),
        tier_config,
        full: opts.full,
        current_version,
        file_shapes,
        stable_sampling: opts.stable_sampling,
        estimate: opts.estimate,
        quota: QuotaGate::default(),
    });

    // ── Interleaved concurrent LLM + per-entity DB writes ────────────────────
    //
    // Each entity is persisted to the DB *as soon as* its LLM call returns,
    // not after the entire pass completes. This bounds the work-loss window
    // on interrupt to ~concurrency in-flight entities, instead of the whole
    // pass.
    let mut stream = futures::stream::iter(candidates)
        .map(|entity| {
            let ctx = Arc::clone(&ctx);
            async move { process_entity(&ctx, &entity).await }
        })
        .buffer_unordered(concurrency);

    let mut completed: u64 = 0;
    while let Some(outcome) = stream.next().await {
        completed += 1;
        match outcome {
            PurposeOutcome::Skip => {
                stats.skipped += 1;
            }
            PurposeOutcome::NotStarted => {}
            PurposeOutcome::QuotaStop(reason) => {
                tracing::warn!("[purpose] stopping: {reason}");
                stats.stopped_reason.get_or_insert(reason);
            }
            PurposeOutcome::Failed(msg) => {
                tracing::warn!("purpose pass failed for entity {completed}/{total}: {msg}");
                stats.failed += 1;
            }
            PurposeOutcome::Extracted(ext) => {
                if !opts.estimate {
                    db.purpose_upsert(&ext.purpose)?;
                    for be in &ext.block_entities {
                        db.entity_upsert(be)?;
                    }
                    for block in &ext.blocks {
                        db.block_upsert(&block.entity_block)?;
                    }
                    for edge in &ext.edges {
                        db.edge_upsert(edge)?;
                    }
                }
                tier_counts[ext.tier as usize] += 1;
                stats.processed += 1;
                if ext.restaled {
                    stats.restaled += 1;
                }
            }
        }

        if completed.is_multiple_of(25) {
            tracing::info!("[purpose] {completed}/{total} entities");
        }
    }

    // ── Populate concurrency stats into PassStats ─────────────────────────────
    if let Some(limiter) = llm_haiku.concurrency_limiter() {
        let cs = limiter.stats();
        stats.requests_made = Some(cs.requests_made);
        stats.avg_concurrency = Some(cs.avg_concurrency);
        stats.peak_concurrency = Some(cs.peak_concurrency);
        tracing::info!(
            "[purpose] avg_concurrency={:.1} peak={} requests={}",
            cs.avg_concurrency,
            cs.peak_concurrency,
            cs.requests_made,
        );
        limiter.reset();
    }

    if stats.restaled > 0 {
        tracing::info!(
            "[purpose] re-derived {} entities whose grounding changed",
            stats.restaled
        );
    }
    tracing::info!("{}", ctx.grounding.log_line("purpose"));
    tracing::info!(
        "[purpose] tier distribution: haiku={} sonnet={} opus={}",
        tier_counts[ModelTier::Haiku as usize],
        tier_counts[ModelTier::Sonnet as usize],
        tier_counts[ModelTier::Opus as usize],
    );

    Ok(stats)
}

// ─── Per-entity async work (read-only + LLM) ─────────────────────────────────

struct PassContext {
    grounding: GroundingContext,
    db: Arc<dyn StorageBackend>,
    corpus_id: String,
    adapter: Arc<dyn SourceAdapter>,
    llm_haiku: Arc<dyn LlmProvider>,
    llm_sonnet: Arc<dyn LlmProvider>,
    llm_opus: Arc<dyn LlmProvider>,
    tier_config: TierConfig,
    full: bool,
    current_version: Option<String>,
    /// `file_location_uri -> file_shape_hash`, the Layer-2 cache key boundary.
    file_shapes: HashMap<String, String>,
    stable_sampling: bool,
    /// Render prompts only: never write cache entries.
    estimate: bool,
    quota: QuotaGate,
}

async fn process_entity(ctx: &PassContext, entity: &Entity) -> PurposeOutcome {
    if ctx.quota.is_tripped() {
        return PurposeOutcome::NotStarted;
    }
    let db = &ctx.db;
    let corpus_id = ctx.corpus_id.as_str();
    let adapter = &ctx.adapter;
    let llm_haiku = &ctx.llm_haiku;
    let llm_sonnet = &ctx.llm_sonnet;
    let llm_opus = &ctx.llm_opus;
    let tier_config = &ctx.tier_config;
    let full = ctx.full;
    // Fetch content via first location.
    let (content, chunk_language) = match entity.first_location.as_ref() {
        Some(loc) => match db.chunk_get_by_uri(&loc.uri()) {
            Ok(Some(chunk)) => (chunk.content, chunk.language),
            _ => return PurposeOutcome::Skip,
        },
        None => return PurposeOutcome::Skip,
    };

    // Compute routing inputs.
    let in_deg = db.entity_in_degree(corpus_id, &entity.id).unwrap_or(0);
    let out_deg = db.entity_out_degree(corpus_id, &entity.id).unwrap_or(0);
    let first_loc_uri = entity.first_location.as_ref().map(|l| l.uri());
    // Prefer the language the adapter persisted on the chunk (covers extensionless
    // scripts); fall back to the URI extension for rows written before it existed.
    let language = chunk_language.unwrap_or_else(|| {
        first_loc_uri
            .as_deref()
            .map(detect_language_from_uri)
            .unwrap_or("unknown")
            .to_string()
    });
    let mut routing = adapter.static_routing_inputs(&language, &content, &entity.canonical_name);
    routing.kind = entity.kind.clone();
    routing.in_degree = in_deg;
    routing.out_degree = out_deg;

    let router = ModelTierRouter::new(tier_config);
    let tier = router.route(&routing);
    let llm: &dyn LlmProvider = match tier {
        ModelTier::Haiku => llm_haiku.as_ref(),
        ModelTier::Sonnet => llm_sonnet.as_ref(),
        ModelTier::Opus => llm_opus.as_ref(),
    };

    tracing::debug!(
        "[purpose] entity={} tier={} kind={} in_deg={} out_deg={} fallible={} panics={}",
        entity.id,
        tier,
        entity.kind,
        in_deg,
        out_deg,
        routing.is_fallible,
        routing.panic_call_count,
    );

    // Idempotency: skip if this exact model already produced an artifact with
    // the entity's current grounding. An artifact made with another grounding
    // is stale: re-derive it.
    let model_name = llm.name();
    let grounding = match ctx.grounding.build_for(entity, &content) {
        Ok(g) => g,
        Err(e) => return PurposeOutcome::Failed(format!("grounding for {}: {e}", entity.id)),
    };
    let mut restaled = false;
    if !full && let Ok(Some(existing)) = db.purpose_get_for_model(corpus_id, &entity.id, model_name)
    {
        if grounding.matches_artifact(existing.grounding_hash.as_deref()) {
            return PurposeOutcome::Skip;
        }
        restaled = true;
    }

    // Fetch existing summary text if available.
    let summary_opt = db
        .summary_get(
            corpus_id,
            &crate::types::SummaryTargetKind::Entity,
            &entity.id,
        )
        .ok()
        .flatten()
        .map(|s| s.text);

    // Layer-2 cache: keyed by (entity, file-shape, model). On a hit, the LLM
    // call is skipped entirely; on a miss, derive then store. Consulted even
    // under `--full` (which only bypasses the head-idempotency guard above).
    let file_shape_hash = entity
        .first_location
        .as_ref()
        .and_then(|loc| ctx.file_shapes.get(&loc.uri()))
        .cloned()
        .unwrap_or_default();
    let cache_key = Layer2CacheKey {
        artifact_kind: "purpose".to_string(),
        entity_id: Some(entity.id.clone()),
        // Ungrounded entities keep the key they always had.
        content_hash: grounding.artifact_hash().to_string(),
        file_shape_hash,
        model: model_name.to_string(),
        stable_sampling: ctx.stable_sampling,
    };
    let derived = match layer2_cache::cache_get::<crate::adapter::ExtractedPurpose>(
        db.as_ref(),
        &cache_key,
    ) {
        Ok(Some(hit)) => Ok(Some(hit)),
        Ok(None) => {
            match extract_with_retry(
                adapter.as_ref(),
                entity,
                grounding.content_or(&content),
                summary_opt.as_deref(),
                grounding.block_opt(),
                llm,
            )
            .await
            {
                Ok(Some(fresh)) => {
                    let sha = ctx.current_version.as_deref().unwrap_or("");
                    if !ctx.estimate
                        && let Err(e) = layer2_cache::cache_put_grounded(
                            db.as_ref(),
                            &cache_key,
                            &fresh,
                            sha,
                            grounding.block_opt(),
                        )
                    {
                        tracing::warn!("purpose cache_put failed for {}: {e}", entity.id);
                    }
                    Ok(Some(fresh))
                }
                other => other,
            }
        }
        Err(e) => Err(e),
    };

    // Call adapter with retry.
    match derived {
        Ok(Some(extracted)) => {
            let now = chrono::Utc::now().to_rfc3339();
            let model = llm.name().to_string();
            let tier_str = model_tier(&model).to_string();
            let version = ctx.current_version.clone();
            let purpose = EntityPurpose {
                entity_id: entity.id.clone(),
                corpus_id: corpus_id.to_string(),
                purpose: extracted.purpose,
                model,
                model_tier: tier_str,
                generated_at: now.clone(),
                provenance: version.as_deref().map(Provenance::concrete),
                grounding_hash: Some(grounding.artifact_hash().to_string()),
            };

            let mut block_entities = Vec::new();
            let mut blocks = Vec::new();
            let mut edges = Vec::new();

            for (i, block) in extracted.blocks.iter().enumerate() {
                let block_entity_id = format!("{}:block:{}", entity.id, i);
                let block_entity = Entity::new(
                    block_entity_id.clone(),
                    corpus_id.to_string(),
                    block.label.clone(),
                    "block".to_string(),
                );
                block_entities.push(block_entity);

                let eb = EntityBlock {
                    id: Uuid::new_v4().to_string(),
                    entity_id: entity.id.clone(),
                    corpus_id: corpus_id.to_string(),
                    label: block.label.clone(),
                    description: block.description.clone(),
                    position: i as i64,
                    provenance: version.as_deref().map(Provenance::concrete),
                };
                blocks.push(BlockData { entity_block: eb });

                let edge = crate::types::Edge {
                    id: Uuid::new_v4().to_string(),
                    corpus_id: corpus_id.to_string(),
                    from_entity_id: entity.id.clone(),
                    to_entity_id: block_entity_id,
                    kind: "defines".to_string(),
                    location: crate::types::Location::new(corpus_id, ""),
                    confidence: 0.5,
                    provenance: version.as_deref().map(Provenance::concrete),
                    ..Default::default()
                };
                edges.push(edge);
            }

            PurposeOutcome::Extracted(Box::new(ExtractedPurpose {
                tier,
                restaled,
                purpose,
                blocks,
                edges,
                block_entities,
            }))
        }
        Ok(None) => PurposeOutcome::Skip,
        Err(e) => match ctx.quota.check(&e) {
            Some(reason) => PurposeOutcome::QuotaStop(reason),
            None => PurposeOutcome::Failed(format!("{}: {e}", entity.id)),
        },
    }
}

// ─── Helpers ──────────────────────────────────────────────────────────────────

fn detect_language_from_uri(uri: &str) -> &'static str {
    let path = uri.split('#').next().unwrap_or(uri);
    if path.ends_with(".rs") {
        "rust"
    } else if path.ends_with(".ts") || path.ends_with(".tsx") || path.ends_with(".js") {
        "typescript"
    } else if path.ends_with(".py") {
        "python"
    } else if path.ends_with(".go") {
        "go"
    } else if path.ends_with(".php") {
        "php"
    } else {
        "unknown"
    }
}

async fn extract_with_retry(
    adapter: &dyn SourceAdapter,
    entity: &Entity,
    content: &str,
    summary: Option<&str>,
    grounding: Option<&str>,
    llm: &dyn LlmProvider,
) -> anyhow::Result<Option<crate::adapter::ExtractedPurpose>> {
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        match adapter
            .extract_purpose_grounded(entity, content, summary, grounding, llm)
            .await
        {
            Ok(result) => return Ok(result),
            Err(e) => {
                if let Some(LlmError::RateLimited { retry_after_secs }) =
                    e.downcast_ref::<LlmError>()
                    && attempts < MAX_RETRIES
                {
                    let backoff = *retry_after_secs;
                    tracing::warn!(
                        "purpose pass rate limited; backing off {backoff}s (attempt {attempts})"
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(backoff)).await;
                    continue;
                }
                if let Some(LlmError::Timeout { .. }) = e.downcast_ref::<LlmError>()
                    && attempts < MAX_RETRIES
                {
                    let backoff = 5u64 * 2u64.pow(attempts - 1);
                    tracing::warn!(
                        "purpose pass timeout; backing off {backoff}s (attempt {attempts})"
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(backoff)).await;
                    continue;
                }
                return Err(e);
            }
        }
    }
}
