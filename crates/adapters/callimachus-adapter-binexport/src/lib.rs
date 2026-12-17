//! Callimachus adapter for **binary-export bundles**: per function the
//! decompiled C and the CPU disassembly, plus referenced tables, hardware
//! ports and RAM locations. See `docs/binary-export.md` for the format.

pub mod bundle;
pub mod code_map;
pub mod content;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use callimachus_adapter_code::c::address_of_name;
use callimachus_adapter_code::{
    CodeAdapter, ExtractedCodeStructure, analyse_c, edge_id, entity_id, summarizer::PromptOptions,
};
use callimachus_adapter_contract::{
    Chunk, DiscoveredSource, Edge, Entity, EntityMerge, ExtractedContract, ExtractedPurpose,
    ExtractedSemantic, ExtractedStructure, LocationRef, SourceAdapter,
};
use callimachus_llm::LlmProvider;

use bundle::parse_address;
pub use bundle::{Bundle, merge_platform_config};
pub use code_map::code_map;

/// Confidence for entities that come straight from the bundle.
const BUNDLE_CONFIDENCE: f32 = 0.9;

pub struct BinExportAdapter {
    /// Parsed bundles keyed by bundle path. `discover` refreshes the entry; the
    /// bundle-level jsonl files are otherwise read once per adapter instance.
    by_path: Mutex<HashMap<PathBuf, Arc<Bundle>>>,
    /// corpus id → bundle path, recorded when chunking.
    by_corpus: Mutex<HashMap<String, PathBuf>>,
    /// Per-function problems `chunk` tolerated, drained by the chunk pass.
    warnings: Mutex<Vec<(String, String)>>,
    code: CodeAdapter,
}

impl BinExportAdapter {
    pub fn new() -> Self {
        Self {
            by_path: Mutex::default(),
            by_corpus: Mutex::default(),
            warnings: Mutex::default(),
            code: CodeAdapter::with_prompt_options(PromptOptions {
                // `trim_for_prompt` applies the real budget (C 4,000 + asm 3,000).
                code_cap: Some(content::C_BUDGET + content::ASM_BUDGET + 200),
                disassembly_marker: Some(content::DISASSEMBLY_MARKER),
            }),
        }
    }

    fn load(&self, root: &Path, refresh: bool) -> Result<Arc<Bundle>> {
        let mut cache = self.by_path.lock().unwrap();
        if !refresh && let Some(b) = cache.get(root) {
            return Ok(b.clone());
        }
        let bundle = Arc::new(Bundle::load(root)?);
        cache.insert(root.to_path_buf(), bundle.clone());
        Ok(bundle)
    }

    fn bundle_for_corpus(&self, corpus_id: &str) -> Result<Arc<Bundle>> {
        let path = self
            .by_corpus
            .lock()
            .unwrap()
            .get(corpus_id)
            .cloned()
            .ok_or_else(|| {
                anyhow!(
                    "binary-export bundle for corpus {corpus_id:?} is not known to this adapter"
                )
            })?;
        self.load(&path, false)
    }
}

impl Default for BinExportAdapter {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl SourceAdapter for BinExportAdapter {
    fn kind(&self) -> &str {
        bundle::BUNDLE_KIND
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn attach_corpus(&self, corpus_id: &str, source: &str) {
        self.by_corpus
            .lock()
            .unwrap()
            .insert(corpus_id.to_string(), PathBuf::from(source));
    }

    fn take_chunk_warnings(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.warnings.lock().unwrap())
    }

    fn summary_levels(&self) -> Vec<&'static str> {
        vec!["function"]
    }

    fn reuse_single_child_summary(&self) -> bool {
        true
    }

    async fn discover(&self, source: &str) -> Result<Vec<DiscoveredSource>> {
        let root = Path::new(source);
        if !root.is_dir() {
            bail!("binary-export source must be a bundle folder: {source}");
        }
        // Validates format/kind and refreshes the cached bundle.
        self.load(root, true)?;
        Ok(vec![DiscoveredSource {
            path: source.to_string(),
            kind: "bundle".to_string(),
            meta: serde_json::Value::Object(Default::default()),
        }])
    }

    async fn chunk(&self, source: &DiscoveredSource) -> Result<Vec<Chunk>> {
        let corpus_id = source
            .meta
            .get("corpus_id")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let root = PathBuf::from(&source.path);
        let bundle = self.load(&root, false)?;
        self.by_corpus
            .lock()
            .unwrap()
            .insert(corpus_id.clone(), root);

        let mut chunks = Vec::with_capacity(bundle.functions.len());
        for f in &bundle.functions {
            let address = parse_address(&f.address)?;
            let mut missing: Vec<String> = Vec::new();
            let mut read = |rel: &str| -> Result<Option<String>> {
                let text = bundle.read_text(rel)?;
                if text.is_none() {
                    missing.push(format!(
                        "{} (0x{address:x}): file {rel} is missing from the bundle",
                        f.name
                    ));
                }
                Ok(text)
            };
            let c_text = match (&f.c, f.decompile_ok) {
                (Some(rel), true) => read(rel)?,
                _ => None,
            };
            let asm_text = match &f.asm {
                Some(rel) => read(rel)?,
                None => None,
            };
            let text = content::build_content(f, address, c_text.as_deref(), asm_text.as_deref());
            let mut chunk = Chunk::new(
                corpus_id.clone(),
                None,
                "function".to_string(),
                callimachus_adapter_contract::Location::new(
                    corpus_id.clone(),
                    content::location_path(address),
                ),
                text,
            );
            chunk.language = Some("c".to_string());
            if !missing.is_empty() {
                let mut w = self.warnings.lock().unwrap();
                w.extend(missing.into_iter().map(|m| (chunk.id.clone(), m)));
            }
            chunks.push(chunk);
        }
        Ok(chunks)
    }

    async fn extract_structure(&self, chunk: &Chunk) -> Result<ExtractedStructure> {
        let bundle = self.bundle_for_corpus(&chunk.corpus_id)?;
        let address = content::address_of_path(&chunk.location.path)
            .ok_or_else(|| anyhow!("not a function chunk: {}", chunk.location.path))?;
        let func = bundle
            .function_at(address)
            .ok_or_else(|| anyhow!("no function at 0x{address:x} in bundle"))?;
        let corpus = chunk.corpus_id.as_str();
        let canonical = format!("0x{address:x}");
        // Function ids are address-based: names repeat (`caseD_1` per switch).
        let from_id = entity_id(corpus, &canonical);
        let c_from_id = entity_id(corpus, &func.name);

        let mut entities: Vec<Entity> = Vec::new();
        let mut edges: Vec<Edge> = Vec::new();

        let bundle_entity = |name: &str, kind: &str, aliases: Vec<String>, desc: Option<String>| {
            let mut e = Entity::new(
                entity_id(corpus, name),
                corpus.to_string(),
                name.to_string(),
                kind.to_string(),
            );
            e.aliases = aliases;
            e.description = desc;
            e.first_location = Some(chunk.location.clone());
            e.last_location = Some(chunk.location.clone());
            e.appearance_count = 1;
            e.confidence = BUNDLE_CONFIDENCE;
            e
        };
        let bundle_edge = |kind: &str, to_id: &str| {
            let mut e = Edge::new(
                edge_id(corpus, &from_id, kind, to_id, "production"),
                corpus.to_string(),
                from_id.clone(),
                to_id.to_string(),
                kind.to_string(),
                chunk.location.clone(),
            );
            e.origin_scope = "production".to_string();
            e
        };

        let (c_part, _) = content::split_content(&chunk.content);
        let analysed: ExtractedCodeStructure = analyse_c(chunk, c_part, true)?;

        let table_entity = |t: &bundle::TableRecord| -> Result<Entity> {
            let mut aliases = vec![canonical_of(&t.address)?];
            if let Some(entry) = &t.entry {
                aliases.push(format!("entry:{entry}"));
            }
            if let Some(n) = t.count {
                aliases.push(format!("count:{n}"));
            }
            let desc = t.kind.as_deref().map(|k| format!("{k} table"));
            Ok(bundle_entity(&t.name, "table", aliases, desc))
        };
        let port_entity = |p: &bundle::PortRecord| -> Result<Entity> {
            let mut aliases = vec![canonical_of(&p.address)?];
            aliases.extend(p.port.clone());
            Ok(bundle_entity(&p.name, "port", aliases, None))
        };
        let ram_entity = |r: &bundle::RamRecord| -> Result<Entity> {
            Ok(bundle_entity(
                &r.name,
                "variable",
                vec![canonical_of(&r.address)?],
                None,
            ))
        };

        for t in bundle.tables_read_by(address) {
            let e = table_entity(t)?;
            edges.push(bundle_edge("uses_table", &e.id));
            entities.push(e);
        }
        for a in bundle.ports_used_by(address) {
            let e = port_entity(a.record)?;
            if a.reads {
                edges.push(bundle_edge("reads", &e.id));
            }
            if a.writes {
                edges.push(bundle_edge("writes", &e.id));
            }
            entities.push(e);
        }
        for a in bundle.ram_used_by(address) {
            let e = ram_entity(a.record)?;
            if a.reads {
                edges.push(bundle_edge("reads", &e.id));
            }
            if a.writes {
                edges.push(bundle_edge("writes", &e.id));
            }
            entities.push(e);
        }

        // Reconcile C-side variable stubs with bundle entities by address: the
        // C spells a table `PTR_DAT_xxxx` where the bundle says `DAT_xxxx`.
        // They are one entity; the bundle's id and name win and the C spelling
        // becomes an alias. `remap` re-points the C edges.
        let mut remap: HashMap<String, String> = HashMap::new();
        let mut c_spellings: Vec<(String, String)> = Vec::new(); // (bundle id, C name)
        let mut extra_bundle: Vec<Entity> = Vec::new();
        for e in analysed.entities.iter().filter(|e| e.kind == "variable") {
            let Some(addr) = e.aliases.iter().find_map(|a| {
                a.strip_prefix("0x")
                    .and_then(|h| u64::from_str_radix(h, 16).ok())
            }) else {
                continue;
            };
            let found = if let Some(t) = bundle.tables.iter().find(|t| addr_is(&t.address, addr)) {
                Some(table_entity(t)?)
            } else if let Some(p) = bundle.ports.iter().find(|p| addr_is(&p.address, addr)) {
                Some(port_entity(p)?)
            } else if let Some(r) = bundle.ram.iter().find(|r| addr_is(&r.address, addr)) {
                Some(ram_entity(r)?)
            } else if let Some(f) = bundle.function_at(addr) {
                // A function address taken as a value (`p = FUN_xxxx;`).
                let canonical = format!("0x{addr:x}");
                let mut fe = bundle_entity(
                    &canonical,
                    "function",
                    vec![canonical.clone(), f.name.clone()],
                    None,
                );
                fe.canonical_name = f.name.clone();
                fe.confidence = 1.0;
                Some(fe)
            } else {
                None
            };
            let Some(be) = found else { continue };
            if be.id != e.id {
                remap.insert(e.id.clone(), be.id.clone());
                c_spellings.push((be.id.clone(), e.canonical_name.clone()));
                extra_bundle.push(be);
            }
        }
        for be in extra_bundle {
            if !entities.iter().any(|e| e.id == be.id) {
                entities.push(be);
            }
        }
        for (id, spelling) in c_spellings {
            if let Some(e) = entities.iter_mut().find(|e| e.id == id)
                && !e.aliases.contains(&spelling)
            {
                e.aliases.push(spelling);
            }
        }

        // C analysis of the C part. The synthetic per-chunk `file` entity and
        // its `defines` edges carry no information here, so they are dropped.
        let file_ids: Vec<String> = analysed
            .entities
            .iter()
            .filter(|e| e.kind == "file")
            .map(|e| e.id.clone())
            .collect();
        let mut seen_entities: std::collections::HashSet<String> =
            entities.iter().map(|e| e.id.clone()).collect();
        let mut seen_edges: std::collections::HashSet<String> =
            edges.iter().map(|e| e.id.clone()).collect();

        let mut function_seen = false;
        for mut e in analysed
            .entities
            .into_iter()
            .filter(|e| e.kind != "file" && !remap.contains_key(&e.id))
        {
            if e.id == c_from_id && e.kind == "function" {
                function_seen = true;
                e.id = from_id.clone();
                e.canonical_name = func.name.clone();
                for alias in [canonical.clone(), func.name.clone()] {
                    if !e.aliases.contains(&alias) {
                        e.aliases.push(alias);
                    }
                }
            }
            if seen_entities.insert(e.id.clone()) {
                entities.push(e);
            }
        }
        if !function_seen {
            let mut e = bundle_entity(
                &canonical,
                "function",
                vec![canonical.clone(), func.name.clone()],
                None,
            );
            e.canonical_name = func.name.clone();
            e.confidence = 1.0;
            if seen_entities.insert(e.id.clone()) {
                entities.push(e);
            }
        }
        let by_name = functions_by_name(corpus, &bundle);
        for mut e in analysed
            .edges
            .into_iter()
            .filter(|e| !(e.kind == "defines" && file_ids.contains(&e.from_entity_id)))
        {
            if e.from_entity_id == c_from_id {
                e.from_entity_id = from_id.clone();
            }
            if let Some(to) = remap.get(&e.to_entity_id) {
                e.to_entity_id = to.clone();
            }
            let targets = if e.kind == "calls" {
                resolve_callee(corpus, &bundle, &by_name, &e.to_entity_id)
            } else {
                None
            };
            match targets {
                // Bundle-known callee: one edge per candidate; a name shared
                // by several functions is ambiguous, so each candidate gets
                // the edge at confidence 0.5 (a unique match gets bundle confidence).
                Some(ids) => {
                    let confidence = if ids.len() > 1 {
                        0.5
                    } else {
                        BUNDLE_CONFIDENCE
                    };
                    for to in ids {
                        let mut ce = e.clone();
                        ce.to_entity_id = to;
                        ce.confidence = confidence;
                        ce.id = edge_id(
                            corpus,
                            &ce.from_entity_id,
                            &ce.kind,
                            &ce.to_entity_id,
                            &ce.origin_scope,
                        );
                        if seen_edges.insert(ce.id.clone()) {
                            edges.push(ce);
                        }
                    }
                }
                None => {
                    e.id = edge_id(
                        corpus,
                        &e.from_entity_id,
                        &e.kind,
                        &e.to_entity_id,
                        &e.origin_scope,
                    );
                    if seen_edges.insert(e.id.clone()) {
                        edges.push(e);
                    }
                }
            }
        }

        Ok(ExtractedStructure {
            parent_path: chunk.parent_path.clone(),
            child_paths: vec![],
            structural_entities: entities,
            structural_edges: edges,
        })
    }

    async fn extract_with_llm(
        &self,
        _chunk: &Chunk,
        _llm: &dyn LlmProvider,
    ) -> Result<Option<ExtractedSemantic>> {
        Ok(None)
    }

    async fn summarize(
        &self,
        chunk: &Chunk,
        llm: &dyn LlmProvider,
        depth: &str,
    ) -> Result<Option<String>> {
        self.summarize_grounded(chunk, llm, depth, None).await
    }

    async fn summarize_grounded(
        &self,
        chunk: &Chunk,
        llm: &dyn LlmProvider,
        depth: &str,
        grounding: Option<&str>,
    ) -> Result<Option<String>> {
        if depth == "function" {
            let mut trimmed = chunk.clone();
            trimmed.content = content::trim_for_prompt(&chunk.content);
            return self
                .code
                .summarize_grounded(&trimmed, llm, depth, grounding)
                .await;
        }
        self.code
            .summarize_grounded(chunk, llm, depth, grounding)
            .await
    }

    async fn resolve_aliases(
        &self,
        _entities: &[Entity],
        _llm: &dyn LlmProvider,
    ) -> Result<Vec<EntityMerge>> {
        Ok(vec![])
    }

    fn format_location(&self, chunk: &Chunk) -> String {
        chunk.location.path.clone()
    }

    fn parse_location(&self, uri: &str) -> Result<LocationRef> {
        let (corpus_id, path) = match uri.strip_prefix("calli://") {
            Some(rest) => rest
                .split_once('/')
                .map(|(c, p)| (c.to_string(), p.to_string()))
                .ok_or_else(|| anyhow!("invalid calli URI: {uri}"))?,
            None => (String::new(), uri.to_string()),
        };
        if content::address_of_path(&path).is_none() {
            bail!("not a binary-export location (expected fn/<addr8>): {uri}");
        }
        Ok(LocationRef { corpus_id, path })
    }

    fn annotate_source(
        &self,
        content: &str,
        language: &str,
        fields: &[callimachus_adapter_contract::FieldName],
    ) -> String {
        let split = content
            .find(content::DISASSEMBLY_MARKER)
            .unwrap_or(content.len());
        let (c_part, asm_part) = content.split_at(split);
        let marker_end = asm_part.find('\n').map_or(asm_part.len(), |i| i + 1);
        let (marker, asm) = asm_part.split_at(marker_end);
        format!(
            "{}{marker}{}",
            self.code.annotate_source(c_part, language, fields),
            content::annotate_disassembly(asm, fields)
        )
    }

    async fn extract_purpose(
        &self,
        entity: &Entity,
        content: &str,
        summary: Option<&str>,
        llm: &dyn LlmProvider,
    ) -> Result<Option<ExtractedPurpose>> {
        self.extract_purpose_grounded(entity, content, summary, None, llm)
            .await
    }

    async fn extract_purpose_grounded(
        &self,
        entity: &Entity,
        content: &str,
        summary: Option<&str>,
        grounding: Option<&str>,
        llm: &dyn LlmProvider,
    ) -> Result<Option<ExtractedPurpose>> {
        let trimmed = content::trim_for_prompt(content);
        self.code
            .extract_purpose_grounded(entity, &trimmed, summary, grounding, llm)
            .await
    }

    async fn extract_contract(
        &self,
        entity: &Entity,
        content: &str,
        summary: Option<&str>,
        purpose: Option<&str>,
        signals: &serde_json::Value,
        llm: &dyn LlmProvider,
    ) -> Result<Option<ExtractedContract>> {
        self.extract_contract_grounded(entity, content, summary, purpose, signals, None, llm)
            .await
    }

    async fn extract_contract_grounded(
        &self,
        entity: &Entity,
        content: &str,
        summary: Option<&str>,
        purpose: Option<&str>,
        signals: &serde_json::Value,
        grounding: Option<&str>,
        llm: &dyn LlmProvider,
    ) -> Result<Option<ExtractedContract>> {
        let trimmed = content::trim_for_prompt(content);
        self.code
            .extract_contract_grounded(entity, &trimmed, summary, purpose, signals, grounding, llm)
            .await
    }
}

/// Name-keyed C entity id (`corpus:caseD_1` slug) → ids of every bundle
/// function carrying that name.
fn functions_by_name(corpus: &str, bundle: &Bundle) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for f in &bundle.functions {
        if let Ok(addr) = parse_address(&f.address) {
            map.entry(entity_id(corpus, &f.name))
                .or_default()
                .push(entity_id(corpus, &format!("0x{addr:x}")));
        }
    }
    map
}

/// Resolve a C call target (a name-keyed entity id) to address-keyed function
/// ids: by the address in a `FUN_<hex>` name first, else by name. `None` when
/// the bundle does not know the callee.
fn resolve_callee(
    corpus: &str,
    bundle: &Bundle,
    by_name: &HashMap<String, Vec<String>>,
    to_id: &str,
) -> Option<Vec<String>> {
    let slug = to_id.strip_prefix(corpus)?.strip_prefix(':')?;
    if slug.starts_with("fun_")
        && let Some(addr) = address_of_name(slug)
        && bundle.function_at(addr).is_some()
    {
        return Some(vec![entity_id(corpus, &format!("0x{addr:x}"))]);
    }
    by_name.get(to_id).cloned()
}

fn addr_is(text: &str, addr: u64) -> bool {
    parse_address(text).is_ok_and(|a| a == addr)
}

fn canonical_of(address: &str) -> Result<String> {
    Ok(format!(
        "0x{:x}",
        parse_address(address).context("bundle address")?
    ))
}
