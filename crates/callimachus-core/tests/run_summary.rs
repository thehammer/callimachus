//! The run result reports how many LLM calls were truncated / refused, so a
//! run with mass truncation is obvious in one line.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU32, Ordering},
};

use callimachus_core::{
    adapter::{
        DiscoveredSource, EntityMerge, ExtractedBlock, ExtractedContract, ExtractedPurpose,
        ExtractedSemantic, ExtractedStructure, LocationRef, SourceAdapter,
    },
    indexing::pipeline::{IndexOptions, IndexPipeline},
    storage::{SqliteBackend, StorageBackend},
    types::{Chunk, Corpus, Entity, Location, Pass},
};
use callimachus_llm::{
    CompletionRequest, CompletionResponse, LlmError, LlmProvider, ProviderUsage,
};

const CORPUS: &str = "summary-test";
const ENTITIES: usize = 4;

/// Every call is truncated (`MaxTokensExhausted`); counts them in `usage()`
/// the way the Anthropic provider does.
struct AlwaysTruncated {
    calls: AtomicU32,
}

#[async_trait::async_trait]
impl LlmProvider for AlwaysTruncated {
    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, LlmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(LlmError::MaxTokensExhausted {
            model: "fake".into(),
            max_tokens: 600,
            input_tokens: 1,
            output_tokens: 600,
        })
    }
    fn name(&self) -> &str {
        "fake"
    }
    fn supports_parallel(&self) -> bool {
        false
    }
    fn usage(&self) -> ProviderUsage {
        let n = u64::from(self.calls.load(Ordering::SeqCst));
        ProviderUsage {
            calls: n,
            truncated_calls: n,
            tracks_outcomes: true,
            ..ProviderUsage::default()
        }
    }
    fn reset_usage(&self) {}
}

/// Adapter whose purpose/contract extraction goes through the LLM.
#[derive(Default)]
struct Adapter {
    contract_calls: Mutex<u32>,
}

#[async_trait::async_trait]
impl SourceAdapter for Adapter {
    fn kind(&self) -> &str {
        "quota-test"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    async fn discover(&self, _s: &str) -> anyhow::Result<Vec<DiscoveredSource>> {
        Ok(vec![])
    }
    async fn chunk(&self, _s: &DiscoveredSource) -> anyhow::Result<Vec<Chunk>> {
        Ok(vec![])
    }
    async fn extract_structure(&self, _c: &Chunk) -> anyhow::Result<ExtractedStructure> {
        unreachable!()
    }
    async fn extract_with_llm(
        &self,
        _c: &Chunk,
        _l: &dyn LlmProvider,
    ) -> anyhow::Result<Option<ExtractedSemantic>> {
        Ok(None)
    }
    async fn summarize(
        &self,
        _c: &Chunk,
        _l: &dyn LlmProvider,
        _d: &str,
    ) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
    async fn resolve_aliases(
        &self,
        _e: &[Entity],
        _l: &dyn LlmProvider,
    ) -> anyhow::Result<Vec<EntityMerge>> {
        Ok(vec![])
    }
    fn format_location(&self, chunk: &Chunk) -> String {
        chunk.location.path.clone()
    }
    fn parse_location(&self, uri: &str) -> anyhow::Result<LocationRef> {
        Ok(LocationRef {
            corpus_id: CORPUS.into(),
            path: uri.into(),
        })
    }
    async fn extract_purpose(
        &self,
        _e: &Entity,
        _content: &str,
        _summary: Option<&str>,
        llm: &dyn LlmProvider,
    ) -> anyhow::Result<Option<ExtractedPurpose>> {
        llm.complete(CompletionRequest::default()).await?;
        Ok(Some(ExtractedPurpose {
            purpose: "p".into(),
            blocks: Vec::<ExtractedBlock>::new(),
        }))
    }
    async fn extract_contract(
        &self,
        _e: &Entity,
        _content: &str,
        _summary: Option<&str>,
        _purpose: Option<&str>,
        _signals: &serde_json::Value,
        _llm: &dyn LlmProvider,
    ) -> anyhow::Result<Option<ExtractedContract>> {
        *self.contract_calls.lock().unwrap() += 1;
        Ok(None)
    }
}

#[tokio::test]
async fn run_result_counts_truncated_calls() {
    let db = Arc::new(SqliteBackend::open_in_memory().unwrap());
    let corpus = Corpus::new(
        CORPUS.into(),
        "Summary".into(),
        "quota-test".into(),
        "/tmp/q".into(),
    );
    db.corpus_insert(&corpus).unwrap();
    for i in 0..ENTITIES {
        let loc = Location::new(CORPUS, format!("src/f{i}.rs"));
        db.chunk_upsert(&Chunk::new(
            CORPUS.into(),
            None,
            "module".into(),
            loc.clone(),
            format!("fn f{i}() {{}}"),
        ))
        .unwrap();
        let mut e = Entity::new(
            format!("{CORPUS}:f{i}"),
            CORPUS.into(),
            format!("f{i}"),
            "function".into(),
        );
        e.first_location = Some(loc);
        db.entity_upsert(&e).unwrap();
    }

    let pipeline = IndexPipeline {
        db: Arc::clone(&db) as _,
        adapter: Arc::new(Adapter::default()),
        llm: Arc::new(AlwaysTruncated {
            calls: AtomicU32::new(0),
        }),
        embedder: None,
    };
    let result = pipeline
        .run(
            &corpus,
            IndexOptions {
                passes: vec![Pass::Purpose],
                concurrency: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(result.llm_calls, ENTITIES as u64);
    assert_eq!(result.truncated_calls, ENTITIES as u64);
    assert_eq!(result.refused_calls, 0);
    assert_eq!(
        result.llm_outcome_line(),
        "llm calls=4 ok, 0 failed, truncated=4, refused=0"
    );
}
