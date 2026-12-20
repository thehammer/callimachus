//! A run with no LLM pass makes no LLM call: the budgeted provider is not
//! probed (the probe used to fire a 1-token request on every run) and the run
//! result does not claim any call.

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
    types::{Chunk, Corpus, Entity, Pass},
};
use callimachus_llm::{
    CompletionRequest, CompletionResponse, LlmError, LlmProvider, ProviderUsage, TokenBudget,
};

const CORPUS: &str = "no-llm-test";

/// A provider with a token budget (so the pipeline treats it as the API
/// provider) that counts every probe and every completion as a call.
struct Budgeted {
    budget: Arc<TokenBudget>,
    probes: AtomicU32,
    calls: AtomicU32,
}

impl Budgeted {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            budget: Arc::new(TokenBudget::new("fake")),
            probes: AtomicU32::new(0),
            calls: AtomicU32::new(0),
        })
    }
}

#[async_trait::async_trait]
impl LlmProvider for Budgeted {
    async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, LlmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(LlmError::Other("no completions expected".into()))
    }
    fn name(&self) -> &str {
        "fake"
    }
    fn supports_parallel(&self) -> bool {
        false
    }
    fn usage(&self) -> ProviderUsage {
        ProviderUsage {
            calls: u64::from(
                self.calls.load(Ordering::SeqCst) + self.probes.load(Ordering::SeqCst),
            ),
            tracks_outcomes: true,
            ..ProviderUsage::default()
        }
    }
    fn reset_usage(&self) {}
    async fn probe_rate_limits(&self) {
        self.probes.fetch_add(1, Ordering::SeqCst);
    }
    fn budget(&self) -> Option<Arc<TokenBudget>> {
        Some(self.budget.clone())
    }
}

/// An adapter with nothing to chunk.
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

async fn run_with(passes: Vec<Pass>) -> (Arc<Budgeted>, callimachus_core::indexing::IndexResult) {
    let db = Arc::new(SqliteBackend::open_in_memory().unwrap());
    let corpus = Corpus::new(
        CORPUS.into(),
        "No LLM".into(),
        "quota-test".into(),
        "/tmp/q".into(),
    );
    db.corpus_insert(&corpus).unwrap();
    let llm = Budgeted::new();
    let pipeline = IndexPipeline {
        db: db as _,
        adapter: Arc::new(Adapter::default()),
        llm: llm.clone(),
        embedder: None,
    };
    let result = pipeline
        .run(
            &corpus,
            IndexOptions {
                passes,
                concurrency: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    (llm, result)
}

#[tokio::test]
async fn a_run_with_only_non_llm_passes_makes_no_llm_call() {
    let (llm, result) = run_with(vec![Pass::Chunk, Pass::Structure]).await;
    assert_eq!(llm.probes.load(Ordering::SeqCst), 0, "no rate-limit probe");
    assert_eq!(llm.calls.load(Ordering::SeqCst), 0);
    assert_eq!(result.llm_calls, 0);
    assert!(
        !result.llm_outcome_line().contains("llm calls=1 "),
        "{}",
        result.llm_outcome_line()
    );
}

#[tokio::test]
async fn a_run_with_an_llm_pass_still_probes_the_budgeted_provider() {
    let (llm, _result) = run_with(vec![Pass::Chunk, Pass::Structure, Pass::Purpose]).await;
    assert!(llm.probes.load(Ordering::SeqCst) > 0);
}
