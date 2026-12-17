//! A small `SourceAdapter` for the fact-propagation tests: it answers every
//! summarize, purpose and contract request with one LLM call (so the provider's
//! call counter equals the number of derivations) and remembers *which* entity
//! each derivation was for. It hands the grounding block to the prompt the way
//! the code adapter does, and does not annotate source.
//!
//! Included with `#[path]` by core test targets only (it needs `async_trait`).
#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use callimachus_core::adapter::{
    DiscoveredSource, EntityMerge, ExtractedContract, ExtractedPurpose, ExtractedSemantic,
    ExtractedStructure, LocationRef, SourceAdapter,
};
use callimachus_core::types::{Chunk, Entity};
use callimachus_llm::{CompletionRequest, LlmProvider};

/// Subject recorded for a corpus-level summary.
pub const CORPUS: &str = "corpus";

#[derive(Default)]
pub struct Toy {
    /// `(pass, subject)` per derivation, in arrival order.
    derived: Mutex<Vec<(String, String)>>,
}

impl Toy {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Drain the derivations of `pass`: the sorted subjects (function names;
    /// `"corpus"` for a corpus-level summary).
    pub fn take(&self, pass: &str) -> Vec<String> {
        let mut guard = self.derived.lock().unwrap();
        let mut taken: Vec<String> = guard
            .iter()
            .filter(|(p, _)| p == pass)
            .map(|(_, s)| s.clone())
            .collect();
        guard.retain(|(p, _)| p != pass);
        taken.sort();
        taken
    }

    /// Forget everything recorded so far.
    pub fn clear(&self) {
        self.derived.lock().unwrap().clear();
    }

    fn note(&self, pass: &str, subject: &str) {
        self.derived
            .lock()
            .unwrap()
            .push((pass.to_string(), subject.to_string()));
    }
}

async fn ask(llm: &dyn LlmProvider, pass: &str, prompt: String) {
    llm.complete(CompletionRequest {
        prompt,
        max_tokens: Some(100),
        pass: pass.to_string(),
        ..Default::default()
    })
    .await
    .unwrap();
}

fn prompt_of(block: Option<&str>, content: &str) -> String {
    match block {
        Some(b) => format!("{b}\n{content}"),
        None => content.to_string(),
    }
}

/// The function a chunk of decompiled-style source defines (`FUN_xxxxxxxx`).
fn function_in(content: &str) -> String {
    content
        .find("FUN_")
        .and_then(|i| content.get(i..i + 12))
        .map(String::from)
        .unwrap_or_else(|| CORPUS.to_string())
}

#[async_trait::async_trait]
impl SourceAdapter for Toy {
    fn kind(&self) -> &str {
        "code"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn summary_levels(&self) -> Vec<&'static str> {
        vec!["function"]
    }
    async fn discover(&self, s: &str) -> anyhow::Result<Vec<DiscoveredSource>> {
        Ok(vec![DiscoveredSource {
            path: s.into(),
            kind: "c".into(),
            meta: serde_json::Value::Null,
        }])
    }
    async fn chunk(&self, _s: &DiscoveredSource) -> anyhow::Result<Vec<Chunk>> {
        Ok(vec![])
    }
    async fn extract_structure(&self, _c: &Chunk) -> anyhow::Result<ExtractedStructure> {
        Ok(ExtractedStructure {
            parent_path: None,
            child_paths: vec![],
            structural_entities: vec![],
            structural_edges: vec![],
        })
    }
    async fn extract_with_llm(
        &self,
        _c: &Chunk,
        _l: &dyn LlmProvider,
    ) -> anyhow::Result<Option<ExtractedSemantic>> {
        Ok(None)
    }
    async fn resolve_aliases(
        &self,
        _e: &[Entity],
        _l: &dyn LlmProvider,
    ) -> anyhow::Result<Vec<EntityMerge>> {
        Ok(vec![])
    }
    fn format_location(&self, c: &Chunk) -> String {
        c.location.path.clone()
    }
    fn parse_location(&self, uri: &str) -> anyhow::Result<LocationRef> {
        Ok(LocationRef {
            corpus_id: "game".into(),
            path: uri.into(),
        })
    }

    async fn summarize(
        &self,
        c: &Chunk,
        llm: &dyn LlmProvider,
        depth: &str,
    ) -> anyhow::Result<Option<String>> {
        self.summarize_grounded(c, llm, depth, None).await
    }
    async fn summarize_grounded(
        &self,
        c: &Chunk,
        llm: &dyn LlmProvider,
        depth: &str,
        grounding: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        let subject = if depth == "function" {
            function_in(&c.content)
        } else {
            CORPUS.to_string()
        };
        self.note("summarize", &subject);
        ask(llm, "summarize", prompt_of(grounding, &c.content)).await;
        Ok(Some("a summary".into()))
    }
    async fn extract_purpose(
        &self,
        e: &Entity,
        content: &str,
        summary: Option<&str>,
        llm: &dyn LlmProvider,
    ) -> anyhow::Result<Option<ExtractedPurpose>> {
        self.extract_purpose_grounded(e, content, summary, None, llm)
            .await
    }
    async fn extract_purpose_grounded(
        &self,
        e: &Entity,
        content: &str,
        _summary: Option<&str>,
        grounding: Option<&str>,
        llm: &dyn LlmProvider,
    ) -> anyhow::Result<Option<ExtractedPurpose>> {
        self.note("purpose", &e.canonical_name);
        ask(llm, "purpose", prompt_of(grounding, content)).await;
        Ok(Some(ExtractedPurpose {
            purpose: "p".into(),
            blocks: vec![],
        }))
    }
    async fn extract_contract(
        &self,
        e: &Entity,
        content: &str,
        summary: Option<&str>,
        purpose: Option<&str>,
        signals: &serde_json::Value,
        llm: &dyn LlmProvider,
    ) -> anyhow::Result<Option<ExtractedContract>> {
        self.extract_contract_grounded(e, content, summary, purpose, signals, None, llm)
            .await
    }
    async fn extract_contract_grounded(
        &self,
        e: &Entity,
        content: &str,
        _summary: Option<&str>,
        _purpose: Option<&str>,
        _signals: &serde_json::Value,
        grounding: Option<&str>,
        llm: &dyn LlmProvider,
    ) -> anyhow::Result<Option<ExtractedContract>> {
        self.note("contract", &e.canonical_name);
        ask(llm, "contract", prompt_of(grounding, content)).await;
        Ok(Some(ExtractedContract::default()))
    }
}
