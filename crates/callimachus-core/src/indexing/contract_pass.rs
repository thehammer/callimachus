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
    types::{Corpus, Edge, Entity, EntityContract, Layer2CacheKey},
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

/// Kinds of entities for which we extract contracts.
const CONTRACT_KINDS: &[&str] = &["function", "method", "class", "interface", "module"];

// ─── Per-entity outcome ───────────────────────────────────────────────────────

enum ContractOutcome {
    /// Store a default contract and count as processed.
    DefaultContract {
        entity_id: String,
    },
    /// Contract extracted from LLM.
    Extracted {
        tier: ModelTier,
        /// An artifact existed but was made with a different grounding.
        restaled: bool,
        contract: Box<EntityContract>,
        verified_by_edges: Vec<EdgeSpec>,
        discards_result_edges: Vec<EdgeSpec>,
    },
    /// LLM call failed. Count as `failed` and write NOTHING — leaving the entity
    /// contract-less so a later run retries it. Writing a placeholder here would
    /// silently pollute the index with a NULL-provenance "contract" that masks the
    /// failure (matches purpose/summarize/theme, which all write nothing on failure).
    Failed {
        entity_id: String,
        message: String,
    },
    /// Quota exhausted: carries the `stopped_reason` string.
    QuotaStop(String),
    /// Not started because the quota gate had already tripped.
    NotStarted,
    Skip,
}

/// Lightweight edge spec; resolved to real edges in the serial sink.
struct EdgeSpec {
    from_entity_id: String,
    target_name: String,
    kind: String,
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
    let tier_config = opts.tier_config.clone();
    let mut tier_counts = [0u64; 3];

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
        .filter(|e| CONTRACT_KINDS.contains(&e.kind.as_str()))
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
                || db.contract_get(&corpus.id, &e.id).ok().flatten().is_none()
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
        current_version: current_version.clone(),
        file_shapes,
        stable_sampling: opts.stable_sampling,
        estimate: opts.estimate,
        quota: QuotaGate::default(),
    });

    // ── Interleaved concurrent LLM + per-entity DB writes ────────────────────
    //
    // Each entity is persisted to the DB *as soon as* its LLM call returns,
    // not after the entire pass completes. Bounds the work-loss window on
    // interrupt to ~concurrency in-flight entities, instead of the whole pass.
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
            ContractOutcome::Skip => {
                stats.skipped += 1;
            }
            ContractOutcome::DefaultContract { entity_id } => {
                // Entity has no location or no chunk content — store a default contract now.
                if !opts.estimate {
                    store_default_contract_direct(&db, &corpus.id, &entity_id)?;
                }
                stats.processed += 1;
            }
            ContractOutcome::Extracted {
                tier,
                restaled,
                contract,
                verified_by_edges,
                discards_result_edges,
            } => {
                if restaled {
                    stats.restaled += 1;
                }
                if opts.estimate {
                    stats.processed += 1;
                    continue;
                }
                db.contract_upsert(&contract)?;

                for spec in &verified_by_edges {
                    if let Ok(targets) =
                        db.entity_find_by_name(&contract.corpus_id, &spec.target_name)
                    {
                        for target in &targets {
                            let edge = Edge {
                                id: Uuid::new_v4().to_string(),
                                corpus_id: contract.corpus_id.clone(),
                                from_entity_id: spec.from_entity_id.clone(),
                                to_entity_id: target.id.clone(),
                                kind: spec.kind.clone(),
                                location: crate::types::Location::new(&contract.corpus_id, ""),
                                confidence: 0.5,
                                provenance: current_version.as_deref().map(Provenance::concrete),
                                ..Default::default()
                            };
                            db.edge_upsert(&edge)?;
                        }
                    }
                }

                for spec in &discards_result_edges {
                    if let Ok(targets) =
                        db.entity_find_by_name(&contract.corpus_id, &spec.target_name)
                    {
                        for target in &targets {
                            if matches!(
                                db.contract_get(&contract.corpus_id, &target.id),
                                Ok(Some(ref tc)) if tc.is_fallible
                            ) {
                                let edge = Edge {
                                    id: Uuid::new_v4().to_string(),
                                    corpus_id: contract.corpus_id.clone(),
                                    from_entity_id: spec.from_entity_id.clone(),
                                    to_entity_id: target.id.clone(),
                                    kind: spec.kind.clone(),
                                    location: crate::types::Location::new(&contract.corpus_id, ""),
                                    confidence: 0.5,
                                    provenance: current_version
                                        .as_deref()
                                        .map(Provenance::concrete),
                                    ..Default::default()
                                };
                                db.edge_upsert(&edge)?;
                            }
                        }
                    }
                }

                tier_counts[tier as usize] += 1;
                stats.processed += 1;
            }
            ContractOutcome::NotStarted => {}
            ContractOutcome::QuotaStop(reason) => {
                tracing::warn!("[contract] stopping: {reason}");
                stats.stopped_reason.get_or_insert(reason);
            }
            ContractOutcome::Failed { entity_id, message } => {
                tracing::warn!("contract pass failed for entity {entity_id}: {message}");
                // Write nothing on failure — leave the entity contract-less so a later
                // run retries it. (Previously stored a NULL-provenance placeholder, which
                // silently polluted the index when the LLM was unavailable.)
                stats.failed += 1;
            }
        }

        if completed.is_multiple_of(25) {
            tracing::info!("[contract] {completed}/{total} entities");
        }
    }

    // ── Populate concurrency stats into PassStats ─────────────────────────────
    if let Some(limiter) = llm_haiku.concurrency_limiter() {
        let cs = limiter.stats();
        stats.requests_made = Some(cs.requests_made);
        stats.avg_concurrency = Some(cs.avg_concurrency);
        stats.peak_concurrency = Some(cs.peak_concurrency);
        tracing::info!(
            "[contract] avg_concurrency={:.1} peak={} requests={}",
            cs.avg_concurrency,
            cs.peak_concurrency,
            cs.requests_made,
        );
        limiter.reset();
    }

    if stats.restaled > 0 {
        tracing::info!(
            "[contract] re-derived {} entities whose grounding changed",
            stats.restaled
        );
    }
    tracing::info!("{}", ctx.grounding.log_line("contract"));
    tracing::info!(
        "[contract] tier distribution: haiku={} sonnet={} opus={}",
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
    file_shapes: HashMap<String, String>,
    stable_sampling: bool,
    /// Render prompts only: never write cache entries.
    estimate: bool,
    quota: QuotaGate,
}

async fn process_entity(ctx: &PassContext, entity: &Entity) -> ContractOutcome {
    if ctx.quota.is_tripped() {
        return ContractOutcome::NotStarted;
    }
    let db = &ctx.db;
    let corpus_id = ctx.corpus_id.as_str();
    let adapter = &ctx.adapter;
    let llm_haiku = &ctx.llm_haiku;
    let llm_sonnet = &ctx.llm_sonnet;
    let llm_opus = &ctx.llm_opus;
    let tier_config = &ctx.tier_config;
    let full = ctx.full;

    let (content, chunk_language) = match entity.first_location.as_ref() {
        Some(loc) => match db.chunk_get_by_uri(&loc.uri()) {
            Ok(Some(chunk)) => (chunk.content, chunk.language),
            _ => {
                // No content available — store a default contract immediately.
                // We return a sentinel so the serial sink knows to tally it.
                return ContractOutcome::DefaultContract {
                    entity_id: entity.id.clone(),
                };
            }
        },
        None => {
            return ContractOutcome::DefaultContract {
                entity_id: entity.id.clone(),
            };
        }
    };

    // Prefer the language the adapter persisted on the chunk (covers extensionless
    // scripts); fall back to the URI extension for rows written before it existed.
    let language = chunk_language.unwrap_or_else(|| detect_language(entity).to_string());

    let in_deg = db.entity_in_degree(corpus_id, &entity.id).unwrap_or(0);
    let out_deg = db.entity_out_degree(corpus_id, &entity.id).unwrap_or(0);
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
        "[contract] entity={} tier={} kind={} in_deg={} out_deg={} fallible={} panics={}",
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
        Err(e) => {
            return ContractOutcome::Failed {
                entity_id: entity.id.clone(),
                message: format!("grounding: {e}"),
            };
        }
    };
    let mut restaled = false;
    if !full
        && let Ok(Some(existing)) = db.contract_get_for_model(corpus_id, &entity.id, model_name)
    {
        if grounding.matches_artifact(existing.grounding_hash.as_deref()) {
            return ContractOutcome::Skip;
        }
        restaled = true;
    }

    let summary_opt = db
        .summary_get(
            corpus_id,
            &crate::types::SummaryTargetKind::Entity,
            &entity.id,
        )
        .ok()
        .flatten()
        .map(|s| s.text);

    let purpose_opt = db
        .purpose_get(corpus_id, &entity.id)
        .ok()
        .flatten()
        .map(|p| p.purpose);

    let signals_json = serde_json::json!({
        "language": language,
        "entity_name": entity.canonical_name,
    });

    // Layer-2 cache: keyed by (entity, file-shape, model). Hit → skip LLM.
    let file_shape_hash = entity
        .first_location
        .as_ref()
        .and_then(|loc| ctx.file_shapes.get(&loc.uri()))
        .cloned()
        .unwrap_or_default();
    let cache_key = Layer2CacheKey {
        artifact_kind: "contract".to_string(),
        entity_id: Some(entity.id.clone()),
        // Ungrounded entities keep the key they always had.
        content_hash: grounding.artifact_hash().to_string(),
        file_shape_hash,
        model: model_name.to_string(),
        stable_sampling: ctx.stable_sampling,
    };
    let derived =
        match layer2_cache::cache_get::<crate::adapter::ExtractedContract>(db.as_ref(), &cache_key)
        {
            Ok(Some(hit)) => Ok(Some(hit)),
            Ok(None) => {
                match extract_with_retry(
                    adapter.as_ref(),
                    entity,
                    grounding.content_or(&content),
                    summary_opt.as_deref(),
                    purpose_opt.as_deref(),
                    &signals_json,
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
                            tracing::warn!("contract cache_put failed for {}: {e}", entity.id);
                        }
                        Ok(Some(fresh))
                    }
                    other => other,
                }
            }
            Err(e) => Err(e),
        };

    match derived {
        Ok(Some(extracted)) => {
            let now = chrono::Utc::now().to_rfc3339();
            let model = llm.name().to_string();
            let tier_str = model_tier(&model).to_string();
            let contract = EntityContract {
                entity_id: entity.id.clone(),
                corpus_id: corpus_id.to_string(),
                is_public: extracted.is_public,
                is_must_use: extracted.is_must_use,
                is_deprecated: extracted.is_deprecated,
                is_fallible: extracted.is_fallible,
                is_nullable: extracted.is_nullable,
                is_mutating: extracted.is_mutating,
                is_diverging: extracted.is_diverging,
                has_panic_risk: extracted.has_panic_risk,
                has_unsafe: extracted.has_unsafe,
                is_incomplete: extracted.is_incomplete,
                panic_call_count: extracted.panic_call_count as i64,
                debt_markers: extracted.debt_markers,
                assumptions: extracted.assumptions,
                risks: extracted.risks,
                intent_gap: extracted.intent_gap,
                caller_notes: extracted.caller_notes,
                model,
                model_tier: tier_str,
                generated_at: now,
                provenance: ctx.current_version.as_deref().map(Provenance::concrete),
                grounding_hash: Some(grounding.artifact_hash().to_string()),
            };

            let verified_by_edges = extracted
                .verified_by_names
                .iter()
                .map(|name| EdgeSpec {
                    from_entity_id: entity.id.clone(),
                    target_name: name.clone(),
                    kind: "verified_by".to_string(),
                })
                .collect();

            let discards_result_edges = extracted
                .discards_result_callees
                .iter()
                .map(|name| EdgeSpec {
                    from_entity_id: entity.id.clone(),
                    target_name: name.clone(),
                    kind: "discards_result".to_string(),
                })
                .collect();

            ContractOutcome::Extracted {
                tier,
                restaled,
                contract: Box::new(contract),
                verified_by_edges,
                discards_result_edges,
            }
        }
        Ok(None) => {
            // Adapter chose not to extract — store a default contract.
            ContractOutcome::DefaultContract {
                entity_id: entity.id.clone(),
            }
        }
        Err(e) => match ctx.quota.check(&e) {
            Some(reason) => ContractOutcome::QuotaStop(reason),
            None => ContractOutcome::Failed {
                entity_id: entity.id.clone(),
                message: e.to_string(),
            },
        },
    }
}

// ─── Helpers ──────────────────────────────────────────────────────────────────

fn store_default_contract_direct(
    db: &Arc<dyn StorageBackend>,
    corpus_id: &str,
    entity_id: &str,
) -> anyhow::Result<()> {
    let now = chrono::Utc::now().to_rfc3339();
    let contract = EntityContract {
        entity_id: entity_id.to_string(),
        corpus_id: corpus_id.to_string(),
        model: "unknown".to_string(),
        model_tier: "unknown".to_string(),
        generated_at: now,
        ..EntityContract::default()
    };
    db.contract_upsert(&contract)?;
    Ok(())
}

fn detect_language(entity: &Entity) -> &'static str {
    let uri_owned = entity
        .first_location
        .as_ref()
        .map(|l| l.uri())
        .unwrap_or_default();
    let uri = uri_owned.as_str();
    let path = uri.split('#').next().unwrap_or(uri);
    if path.ends_with(".rs") {
        "rust"
    } else if path.ends_with(".ts") || path.ends_with(".tsx") || path.ends_with(".js") {
        "typescript"
    } else if path.ends_with(".py") {
        "python"
    } else if path.ends_with(".go") {
        "go"
    } else {
        "unknown"
    }
}

#[allow(clippy::too_many_arguments)]
async fn extract_with_retry(
    adapter: &dyn SourceAdapter,
    entity: &Entity,
    content: &str,
    summary: Option<&str>,
    purpose: Option<&str>,
    signals: &serde_json::Value,
    grounding: Option<&str>,
    llm: &dyn LlmProvider,
) -> anyhow::Result<Option<crate::adapter::ExtractedContract>> {
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        match adapter
            .extract_contract_grounded(entity, content, summary, purpose, signals, grounding, llm)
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
                        "contract pass rate limited; backing off {backoff}s (attempt {attempts})"
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(backoff)).await;
                    continue;
                }
                if let Some(LlmError::Timeout { .. }) = e.downcast_ref::<LlmError>()
                    && attempts < MAX_RETRIES
                {
                    let backoff = 5u64 * 2u64.pow(attempts - 1);
                    tracing::warn!(
                        "contract pass timeout; backing off {backoff}s (attempt {attempts})"
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(backoff)).await;
                    continue;
                }
                return Err(e);
            }
        }
    }
}
