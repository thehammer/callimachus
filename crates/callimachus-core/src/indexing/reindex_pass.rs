use std::{collections::HashSet, sync::Arc};

use callimachus_llm::{EmbeddingProvider, LlmProvider};

use crate::{
    adapter::SourceAdapter,
    indexing::{
        change_detector::ChangeSet,
        contract_pass, embed_pass,
        pipeline::{IndexOptions, build_tier_providers, resolve_run_models},
        purpose_pass, semantic_pass, structure_pass, summarize_pass, theme_pass,
    },
    storage::StorageBackend,
    types::Corpus,
};

/// Statistics for an incremental reindex run.
#[derive(Debug, Default)]
pub struct ReindexStats {
    pub added: u64,
    pub modified: u64,
    pub deleted: u64,
}

/// Run an incremental reindex over a `ChangeSet`.
///
/// Steps (when any path changed):
///   1. Re-chunk the whole source tree from the corpus root (git-aware, stable IDs),
///      injecting corpus_id into source meta exactly as the full index does.
///   2. Upsert new content-addressed chunks.
///   3. Find orphaned chunk IDs (old IDs not present in new set) and delete them.
///
/// Then:
///   4. Delete explicitly deleted chunk IDs.
///   5. Re-run structure, semantic, and summarize passes (all idempotent).
///   6. Run alias resolution.
///   7. Re-derive Layer-2 artifacts: purpose, contract, theme (idempotent; per-entity
///      skip keeps it incremental). Omitting these previously left reindexed entities
///      without contracts/purposes and with stale themes.
///   8. Run embed pass when `embedder` is `Some` (idempotent; skipped when `None`).
///   9. Update `corpus.last_indexed_at`.
pub async fn run(
    db: &Arc<dyn StorageBackend>,
    corpus: &Corpus,
    adapter: &Arc<dyn SourceAdapter>,
    llm: &Arc<dyn LlmProvider>,
    embedder: Option<Arc<dyn EmbeddingProvider>>,
    change_set: &ChangeSet,
    opts: &IndexOptions,
) -> anyhow::Result<ReindexStats> {
    let mut stats = ReindexStats::default();

    // Resolve `"latest"` models and build per-tier providers exactly as the
    // full pipeline does. Without this, `calli reindex` / `calli watch` would
    // send the literal id "latest" and every call would be rejected.
    let mut resolved_opts = opts.clone();
    let llm = &resolve_run_models(llm, &mut resolved_opts).await?;
    let opts = &resolved_opts;
    let tiers = build_tier_providers(Arc::clone(llm), &opts.tier_config);

    // ── 1. Re-chunk from the corpus source ROOT and compute orphans ───────────
    //
    // We re-chunk the entire source tree from `corpus.source` (exactly as the full
    // index does in chunk_pass), NOT the individual `changed_paths`. Chunk IDs are
    // content hashes and location URIs are anchored at the path handed to the
    // adapter, so chunking a single changed file path produced empty/relative-wrong
    // locations and a corrupted orphan diff, tripping FK constraints downstream.
    // Chunking is cheap and local; the expensive LLM passes below are idempotent and
    // still only touch new/changed work. `changed_paths` remains the trigger for
    // whether any reindex work is needed at all.
    if !change_set.changed_paths.is_empty() {
        // Snapshot current chunk IDs for the corpus.
        let old_ids: HashSet<String> = db.chunk_list_ids(&corpus.id)?.into_iter().collect();

        // Collect new chunk IDs by re-chunking the whole tree from the source root.
        let mut new_ids: HashSet<String> = HashSet::new();

        let mut sources = adapter.discover(&corpus.source).await?;
        // Inject corpus_id + pipeline flags into each source's meta, exactly as the
        // full index (chunk_pass) does. The adapter reads corpus_id from here to stamp
        // each chunk; omitting it produced chunks with an empty corpus_id that violated
        // the `chunks.corpus_id -> corpora` FK — the root cause of the reindex FK error.
        for source in &mut sources {
            if let Some(obj) = source.meta.as_object_mut() {
                obj.entry("corpus_id")
                    .or_insert_with(|| serde_json::Value::String(corpus.id.clone()));
                obj.insert(
                    "no_git_filter".to_string(),
                    serde_json::Value::Bool(opts.no_git_filter),
                );
            } else {
                source.meta = serde_json::json!({
                    "corpus_id": corpus.id,
                    "no_git_filter": opts.no_git_filter,
                });
            }
        }

        for source in &sources {
            let chunks = adapter.chunk(source).await?;
            for chunk in chunks {
                new_ids.insert(chunk.id.clone());
                if opts.dry_run {
                    continue;
                }
                // Upsert is idempotent: skips existing same-content chunks (content-hash IDs).
                if !db.chunk_has(&chunk.id)? {
                    db.chunk_upsert(&chunk)?;
                    stats.added += 1;
                }
            }
        }

        // Orphans = chunks that existed before but are no longer produced.
        let orphan_ids: Vec<String> = old_ids.difference(&new_ids).cloned().collect();
        for orphan_id in &orphan_ids {
            if opts.dry_run {
                stats.deleted += 1;
                continue;
            }
            db.summary_delete_for_target(&corpus.id, orphan_id)?;
            db.chunk_delete_by_id(orphan_id)?;
            stats.deleted += 1;
        }
    }

    // ── 2. Delete explicitly deleted chunks ───────────────────────────────────
    for chunk_id in &change_set.deleted_chunk_ids {
        if opts.dry_run {
            stats.deleted += 1;
            continue;
        }
        db.summary_delete_for_target(&corpus.id, chunk_id)?;
        db.chunk_delete_by_id(chunk_id)?;
        stats.deleted += 1;
    }

    if opts.dry_run {
        return Ok(stats);
    }

    // ── 3. Re-run downstream passes (all idempotent) ──────────────────────────
    structure_pass::run(Arc::clone(db), corpus, Arc::clone(adapter), opts).await?;
    semantic_pass::run(
        Arc::clone(db),
        corpus,
        Arc::clone(adapter),
        Arc::clone(llm),
        opts,
    )
    .await?;
    summarize_pass::run(
        Arc::clone(db),
        corpus,
        Arc::clone(adapter),
        Arc::clone(&tiers.haiku),
        Arc::clone(&tiers.sonnet),
        Arc::clone(&tiers.opus),
        opts,
    )
    .await?;

    // ── 4. Alias resolution ───────────────────────────────────────────────────
    let all_entities = db.entity_list(&corpus.id)?;
    if !all_entities.is_empty() {
        match adapter.resolve_aliases(&all_entities, llm.as_ref()).await {
            Ok(merges) => {
                for merge in merges {
                    if let Err(e) = db.entity_merge(&merge.keep_id, &merge.absorb_id) {
                        tracing::warn!("entity merge failed during reindex: {e}");
                    }
                }
            }
            Err(e) => tracing::warn!("alias resolution failed during reindex: {e}"),
        }
    }

    // ── 4b. Re-derive Layer-2 artifacts (purpose, contract, theme) ────────────
    //
    // These were previously omitted from reindex, so entities surfaced or changed
    // by an incremental run were left with no contracts/purposes and stale themes —
    // the index drifted internally inconsistent. Each pass is idempotent and skips
    // entities whose artifact is already current (per-entity cache / version check),
    // so unchanged entities cost nothing; only new/changed ones hit the LLM. Tier
    // routing is via opts.tier_config, so we pass `llm` for all three tiers (as the
    // summarize pass above does). Order mirrors the full pipeline: purpose → contract
    // → theme.
    purpose_pass::run(
        Arc::clone(db),
        corpus,
        Arc::clone(adapter),
        Arc::clone(&tiers.haiku),
        Arc::clone(&tiers.sonnet),
        Arc::clone(&tiers.opus),
        opts,
    )
    .await?;
    contract_pass::run(
        Arc::clone(db),
        corpus,
        Arc::clone(adapter),
        Arc::clone(&tiers.haiku),
        Arc::clone(&tiers.sonnet),
        Arc::clone(&tiers.opus),
        opts,
    )
    .await?;
    theme_pass::run(
        Arc::clone(db),
        corpus,
        Arc::clone(adapter),
        Arc::clone(llm),
        opts,
    )
    .await?;

    // ── 5. Run embed pass when an embedder is configured (idempotent) ─────────
    embed_pass::run(db.as_ref(), corpus, embedder, opts).await?;

    // ── 6. Advance the provenance anchor + timestamp ─────────────────────────
    // When a version context is present (set by the reindex command from the
    // corpus HEAD), advance `last_indexed_version` so the next incremental run
    // diffs from this commit instead of re-diffing the same range. Mirrors the
    // full pipeline's History-pass write-back.
    if let Some(manifest) = opts.change_manifest.as_ref() {
        db.corpus_set_last_indexed_version(&corpus.id, &manifest.current_version)?;
    }
    let now = chrono::Utc::now().to_rfc3339();
    db.corpus_set_last_indexed(&corpus.id, &now)?;

    Ok(stats)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use callimachus_llm::{DryRunProvider, LlmProvider};

    use crate::{
        adapter::{
            DiscoveredSource, EntityMerge, ExtractedSemantic, ExtractedStructure, LocationRef,
            SourceAdapter,
        },
        corrections::types::CorrectionKind,
        indexing::{IndexPipeline, change_detector::ChangeSet, pipeline::IndexOptions},
        storage::{SqliteBackend, StorageBackend},
        types::{Chunk, Corpus, Entity, Location},
    };

    use super::run;

    // ── Minimal fake adapter (mirrors pipeline tests) ────────────────────────

    struct FakeAdapter {
        /// Content returned per call (rotates through the vec by path).
        content: std::sync::Mutex<std::collections::HashMap<String, String>>,
        /// `llm.name()` of every provider handed to an LLM-taking method.
        seen_llms: std::sync::Mutex<Vec<String>>,
    }

    impl FakeAdapter {
        fn new() -> Self {
            Self {
                content: std::sync::Mutex::new(Default::default()),
                seen_llms: std::sync::Mutex::new(Vec::new()),
            }
        }
        fn set_content(&self, path: &str, content: &str) {
            self.content
                .lock()
                .unwrap()
                .insert(path.to_string(), content.to_string());
        }
    }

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
                meta: serde_json::json!({ "corpus_id": "test-corpus" }),
            }])
        }

        async fn chunk(&self, source: &DiscoveredSource) -> anyhow::Result<Vec<Chunk>> {
            let corpus_id = "test-corpus";
            let content = {
                let map = self.content.lock().unwrap();
                map.get(&source.path)
                    .cloned()
                    .unwrap_or_else(|| "default content".to_string())
            };
            Ok(vec![Chunk::new(
                corpus_id.to_string(),
                None,
                "chapter".to_string(),
                Location::new(corpus_id, "ch/1"),
                format!("{content} | path={}", source.path),
            )])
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
            llm: &dyn callimachus_llm::LlmProvider,
            _depth: &str,
        ) -> anyhow::Result<Option<String>> {
            self.seen_llms.lock().unwrap().push(llm.name().to_string());
            Ok(Some("[test summary]".to_string()))
        }

        async fn resolve_aliases(
            &self,
            _entities: &[Entity],
            llm: &dyn callimachus_llm::LlmProvider,
        ) -> anyhow::Result<Vec<EntityMerge>> {
            self.seen_llms.lock().unwrap().push(llm.name().to_string());
            Ok(vec![])
        }

        fn format_location(&self, chunk: &Chunk) -> String {
            chunk.location.path.clone()
        }

        fn parse_location(&self, uri: &str) -> anyhow::Result<LocationRef> {
            Ok(LocationRef {
                corpus_id: "test-corpus".to_string(),
                path: uri.to_string(),
            })
        }
    }

    fn setup() -> (Arc<dyn StorageBackend>, Corpus, Arc<FakeAdapter>) {
        let db = SqliteBackend::open_in_memory().unwrap();
        let corpus = Corpus::new(
            "test-corpus".to_string(),
            "Test".to_string(),
            "fake".to_string(),
            "/tmp/test-source".to_string(),
        );
        db.corpus_insert(&corpus).unwrap();
        (Arc::new(db), corpus, Arc::new(FakeAdapter::new()))
    }

    async fn full_index(db: Arc<dyn StorageBackend>, corpus: &Corpus, adapter: Arc<FakeAdapter>) {
        let pipeline = IndexPipeline {
            db: Arc::clone(&db),
            adapter: adapter as Arc<dyn SourceAdapter>,
            llm: Arc::new(DryRunProvider::new()),
            embedder: None,
        };
        pipeline.run(corpus, IndexOptions::default()).await.unwrap();
    }

    // ── Tests ─────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn unchanged_corpus_produces_zero_deletions() {
        let (db, corpus, adapter) = setup();
        adapter.set_content("/tmp/test-source", "chapter one content");
        full_index(Arc::clone(&db), &corpus, Arc::clone(&adapter)).await;

        let count_before = db.chunk_count(&corpus.id).unwrap();

        // Re-index with the same content → chunk IDs unchanged → no orphans.
        let cs = ChangeSet {
            changed_paths: vec!["/tmp/test-source".to_string()],
            ..Default::default()
        };
        let stats = run(
            &db,
            &corpus,
            &(Arc::clone(&adapter) as Arc<dyn SourceAdapter>),
            &(Arc::new(DryRunProvider::new()) as Arc<dyn LlmProvider>),
            None,
            &cs,
            &IndexOptions::default(),
        )
        .await
        .unwrap();

        let count_after = db.chunk_count(&corpus.id).unwrap();

        assert_eq!(count_before, count_after, "chunk count should be unchanged");
        assert_eq!(stats.deleted, 0);
    }

    #[tokio::test]
    async fn explicit_delete_removes_chunk() {
        let (db, corpus, adapter) = setup();
        adapter.set_content("/tmp/test-source", "chapter one content");
        full_index(Arc::clone(&db), &corpus, Arc::clone(&adapter)).await;

        let chunk_ids = db.chunk_list_ids(&corpus.id).unwrap();
        assert_eq!(chunk_ids.len(), 1);
        let victim = chunk_ids[0].clone();

        let cs = ChangeSet {
            deleted_chunk_ids: vec![victim],
            ..Default::default()
        };
        run(
            &db,
            &corpus,
            &(Arc::clone(&adapter) as Arc<dyn SourceAdapter>),
            &(Arc::new(DryRunProvider::new()) as Arc<dyn LlmProvider>),
            None,
            &cs,
            &IndexOptions::default(),
        )
        .await
        .unwrap();

        let count = db.chunk_count(&corpus.id).unwrap();
        assert_eq!(count, 0, "deleted chunk should be gone");
    }

    #[tokio::test]
    async fn idempotent_reindex_adds_zero_chunks() {
        let (db, corpus, adapter) = setup();
        adapter.set_content("/tmp/test-source", "stable content");
        full_index(Arc::clone(&db), &corpus, Arc::clone(&adapter)).await;

        let before = db.chunk_count(&corpus.id).unwrap();

        // Run twice.
        for _ in 0..2 {
            let cs = ChangeSet {
                changed_paths: vec!["/tmp/test-source".to_string()],
                ..Default::default()
            };
            run(
                &db,
                &corpus,
                &(Arc::clone(&adapter) as Arc<dyn SourceAdapter>),
                &(Arc::new(DryRunProvider::new()) as Arc<dyn LlmProvider>),
                None,
                &cs,
                &IndexOptions::default(),
            )
            .await
            .unwrap();
        }

        let after = db.chunk_count(&corpus.id).unwrap();
        assert_eq!(before, after);
    }

    #[tokio::test]
    async fn corrections_survive_reindex() {
        let (db, corpus, adapter) = setup();
        adapter.set_content("/tmp/test-source", "some content");
        full_index(Arc::clone(&db), &corpus, Arc::clone(&adapter)).await;

        // Record a correction via the store directly (backend wraps the same DB).
        // We need to downcast to SqliteBackend to access the raw store; instead use the trait.
        db.correction_insert(
            Some(&corpus.id),
            None,
            &CorrectionKind::Rename {
                entity_id: "e1".to_string(),
                new_name: "New Name".to_string(),
            },
        )
        .unwrap();

        // Reindex.
        let cs = ChangeSet {
            changed_paths: vec!["/tmp/test-source".to_string()],
            ..Default::default()
        };
        run(
            &db,
            &corpus,
            &(Arc::clone(&adapter) as Arc<dyn SourceAdapter>),
            &(Arc::new(DryRunProvider::new()) as Arc<dyn LlmProvider>),
            None,
            &cs,
            &IndexOptions::default(),
        )
        .await
        .unwrap();

        // Correction should still be in the DB.
        let corrections = db.correction_list(&corpus.id).unwrap();
        assert_eq!(corrections.len(), 1, "correction should survive reindex");
    }

    // ── "latest" resolution (shared by `calli reindex` and `calli watch`) ─────

    /// Anthropic-like provider whose model starts as `"latest"`, with a canned
    /// Models API. Like the real provider, it refuses to complete unresolved.
    struct LatestProvider {
        model: String,
        list_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl LlmProvider for LatestProvider {
        async fn complete(
            &self,
            _req: callimachus_llm::CompletionRequest,
        ) -> callimachus_llm::error::Result<callimachus_llm::CompletionResponse> {
            assert_ne!(self.model, "latest", "model \"latest\" was not resolved");
            Ok(callimachus_llm::CompletionResponse {
                text: "ok".into(),
                input_tokens: 1,
                output_tokens: 1,
                model_used: self.model.clone(),
            })
        }
        fn name(&self) -> &str {
            &self.model
        }
        fn supports_parallel(&self) -> bool {
            true
        }
        fn usage(&self) -> callimachus_llm::ProviderUsage {
            Default::default()
        }
        fn reset_usage(&self) {}
        fn with_model_override(&self, model: &str) -> Option<Arc<dyn LlmProvider>> {
            Some(Arc::new(LatestProvider {
                model: model.to_string(),
                list_calls: Arc::clone(&self.list_calls),
            }))
        }
        async fn list_models(
            &self,
        ) -> Option<callimachus_llm::error::Result<Vec<callimachus_llm::models::ModelInfo>>>
        {
            self.list_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some(Ok([
                callimachus_llm::models::HAIKU,
                callimachus_llm::models::SONNET,
                callimachus_llm::models::OPUS,
            ]
            .iter()
            .map(|id| callimachus_llm::models::ModelInfo {
                id: id.to_string(),
                created_at: "2026-01-01T00:00:00Z".into(),
            })
            .collect()))
        }
    }

    async fn reindex_with_latest(opts: IndexOptions) -> (Vec<String>, usize) {
        let (db, corpus, adapter) = setup();
        adapter.set_content("/tmp/test-source", "content");
        full_index(Arc::clone(&db), &corpus, Arc::clone(&adapter)).await;
        adapter.seen_llms.lock().unwrap().clear();
        let list_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let llm: Arc<dyn LlmProvider> = Arc::new(LatestProvider {
            model: "latest".into(),
            list_calls: Arc::clone(&list_calls),
        });
        let cs = ChangeSet {
            changed_paths: vec!["/tmp/test-source".to_string()],
            ..Default::default()
        };
        run(
            &db,
            &corpus,
            &(Arc::clone(&adapter) as Arc<dyn SourceAdapter>),
            &llm,
            None,
            &cs,
            &opts,
        )
        .await
        .unwrap();
        let seen = adapter.seen_llms.lock().unwrap().clone();
        (seen, list_calls.load(std::sync::atomic::Ordering::SeqCst))
    }

    #[tokio::test]
    async fn default_options_resolve_latest_before_any_call() {
        let (seen, list_calls) = reindex_with_latest(IndexOptions::default()).await;
        assert!(list_calls > 0, "Models API was never consulted");
        assert!(seen.iter().all(|n| n != "latest"), "{seen:?}");
    }

    #[tokio::test]
    async fn tiered_options_resolve_latest_per_tier() {
        let mut opts = IndexOptions::default();
        opts.tier_config.enabled = true;
        let (seen, list_calls) = reindex_with_latest(opts).await;
        assert!(list_calls > 0);
        assert!(seen.iter().all(|n| n != "latest"), "{seen:?}");
    }

    #[tokio::test]
    async fn dry_run_does_not_touch_the_models_api() {
        let opts = IndexOptions {
            dry_run: true,
            ..Default::default()
        };
        let (_, list_calls) = reindex_with_latest(opts).await;
        assert_eq!(list_calls, 0);
    }
}
