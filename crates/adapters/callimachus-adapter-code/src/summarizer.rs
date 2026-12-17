use anyhow::Result;
use callimachus_adapter_contract::Chunk;
use callimachus_llm::{CompletionRequest, LlmProvider};

use crate::extractor::ExtractedCodeStructure;
use crate::languages;

/// Prompt knobs for adapters that wrap the code adapter's prompt builders.
///
/// The default is the plain code adapter: the built-in per-prompt character
/// caps and no extra instruction, so existing prompts are byte-identical.
#[derive(Debug, Clone, Copy, Default)]
pub struct PromptOptions {
    /// Replaces the built-in per-prompt code caps (3,000 / 4,000 chars). The
    /// caller is expected to have trimmed the content to its own budget.
    pub code_cap: Option<usize>,
    /// When set and the content contains this marker, the prompt gains a line
    /// telling the model that a disassembly of the same routine follows the C.
    pub disassembly_marker: Option<&'static str>,
}

/// The extra prompt line added when disassembly is present.
pub const DISASSEMBLY_HINT: &str = "The disassembly of the same routine follows the C; use it for register parameters, exact offsets and access widths.";

/// Sentence added to a prompt's instructions when it carries a grounding block.
pub const GROUNDING_INSTRUCTION: &str =
    "Use the names from the verified context (e.g. obj.x, the port names) in your answer.";

/// Start of the observation sub-header in a grounding block (the core crate's
/// `observations::SUBHEADER`); its presence adds [`OBSERVED_INSTRUCTION`].
pub const OBSERVED_MARKER: &str = "Observed in recorded runs";

/// Sentence added after [`GROUNDING_INSTRUCTION`] when the block carries observations.
pub const OBSERVED_INSTRUCTION: &str = "Lines under 'Observed in recorded runs' come from executing the program; prefer them over guesses about when the routine runs, and do not claim behaviour for blocks listed as never reached.";

/// The grounding block as a prompt section (`"\n<block>\n"`), or empty when
/// there is none, so ungrounded prompts stay byte-identical.
pub fn grounding_section(grounding: Option<&str>) -> String {
    match grounding.map(str::trim).filter(|g| !g.is_empty()) {
        Some(g) => format!("\n{g}\n"),
        None => String::new(),
    }
}

/// `"\n<instruction>"` when there is a grounding block, otherwise empty.
pub fn grounding_instruction(grounding: Option<&str>) -> String {
    match grounding.filter(|g| !g.trim().is_empty()) {
        Some(g) if g.lines().any(|l| l.starts_with(OBSERVED_MARKER)) => {
            format!("\n{GROUNDING_INSTRUCTION} {OBSERVED_INSTRUCTION}")
        }
        Some(_) => format!("\n{GROUNDING_INSTRUCTION}"),
        None => String::new(),
    }
}

impl PromptOptions {
    /// Code excerpt for a prompt: at most the cap (or `default_cap`) chars.
    pub fn excerpt<'a>(&self, content: &'a str, default_cap: usize) -> &'a str {
        let cap = self.code_cap.unwrap_or(default_cap);
        &content[..content.floor_char_boundary(cap.min(content.len()))]
    }

    /// `"<hint>\n"` when the content carries disassembly, otherwise empty.
    pub fn hint_line(&self, content: &str) -> String {
        match self.disassembly_marker {
            Some(m) if content.contains(m) => format!("{DISASSEMBLY_HINT}\n"),
            _ => String::new(),
        }
    }
}

/// Generate a 1-3 sentence summary for a code chunk using the LLM.
///
/// Returns `None` for `kind == "file"` chunks (those are covered by their
/// symbol summaries) and for unknown/empty chunks.
pub async fn summarize_chunk(
    chunk: &Chunk,
    structure: &ExtractedCodeStructure,
    llm: &dyn LlmProvider,
) -> Result<Option<String>> {
    summarize_chunk_with(chunk, structure, llm, &PromptOptions::default(), None).await
}

/// [`summarize_chunk`] with explicit [`PromptOptions`].
pub async fn summarize_chunk_with(
    chunk: &Chunk,
    structure: &ExtractedCodeStructure,
    llm: &dyn LlmProvider,
    opts: &PromptOptions,
    grounding: Option<&str>,
) -> Result<Option<String>> {
    // Skip file-level chunks — they're summarized implicitly by their symbols.
    if chunk.kind == "file" {
        return Ok(None);
    }

    // Skip module-level chunks for now.
    if chunk.kind == "module" {
        return Ok(None);
    }

    // Determine language from the location path.
    let language = detect_language_from_chunk(chunk);
    let symbol_name = extract_symbol_from_location(&chunk.location.path);

    let mut doc_comment_section = structure
        .doc_comment
        .as_deref()
        .map(|d| format!("\nDoc comment:\n{d}\n"))
        .unwrap_or_default();
    doc_comment_section.push_str(&opts.hint_line(&chunk.content));
    doc_comment_section.push_str(&grounding_section(grounding));

    let prompt = format!(
        r#"You are summarizing a code chunk for a searchable index.

Language: {language}
Symbol: {symbol_name}
Kind: {kind} (function|class|interface|module)
{doc_comment_section}
Code:
<code>
{content}
</code>

Write a 1-3 sentence summary of what this {kind} does. Focus on purpose and behavior,
not implementation details. If the code is self-explanatory from its name, a single
sentence is sufficient.{grounding_instruction}

Return ONLY the summary text, no JSON, no preamble."#,
        language = language,
        symbol_name = symbol_name,
        kind = chunk.kind,
        content = opts.excerpt(&chunk.content, 3000),
        grounding_instruction = grounding_instruction(grounding),
    );

    let req = CompletionRequest {
        prompt,
        max_tokens: Some(200),
        chunk_id: Some(chunk.id.clone()),
        kind: chunk.kind.clone(),
        pass: "summarize".to_string(),
        ..Default::default()
    };

    let response = llm.complete(req).await?;
    let text = response.text.trim().to_string();

    if text.is_empty() || text == "[dry-run]" {
        Ok(Some(format!("[auto] {} `{}`", chunk.kind, symbol_name)))
    } else {
        Ok(Some(text))
    }
}

/// Generate a 2-3 sentence overview of a source file.
pub async fn summarize_file(chunk: &Chunk, llm: &dyn LlmProvider) -> Result<Option<String>> {
    let language = detect_language_from_chunk(chunk);
    let filename = chunk
        .location
        .path
        .split('/')
        .next_back()
        .unwrap_or(&chunk.location.path);

    if chunk.content.trim().is_empty() {
        return Ok(None);
    }

    let prompt = format!(
        r#"You are summarizing a source file for a searchable index.

Language: {language}
File: {filename}

File content (truncated to 4000 chars):
<code>
{content}
</code>

Write a 2-3 sentence overview of what this file contains and its primary responsibility.
Focus on purpose, not implementation details.

Return ONLY the summary text, no JSON, no preamble."#,
        content = &chunk.content[..chunk
            .content
            .floor_char_boundary(4000.min(chunk.content.len()))],
    );

    let req = CompletionRequest {
        prompt,
        max_tokens: Some(200),
        chunk_id: Some(chunk.id.clone()),
        kind: "file".to_string(),
        pass: "summarize".to_string(),
        ..Default::default()
    };

    let response = llm.complete(req).await?;
    let text = response.text.trim().to_string();

    if text.is_empty() || text == "[dry-run]" {
        Ok(Some(format!("[auto] file `{filename}`")))
    } else {
        Ok(Some(text))
    }
}

/// Generate a high-level repository overview from module-level doc strings.
pub async fn summarize_corpus(
    doc_comments: &[String],
    corpus_id: &str,
    llm: &dyn LlmProvider,
) -> Result<Option<String>> {
    if doc_comments.is_empty() {
        return Ok(None);
    }

    let combined = doc_comments.join("\n\n");
    let prompt = format!(
        r#"You are summarizing a software repository for a searchable index.

Repository: {corpus_id}

Top-level documentation strings from the codebase:
<docs>
{combined}
</docs>

Write a 3-5 sentence overview of what this repository does. Focus on the repository's
purpose and primary capabilities.

Return ONLY the summary text, no JSON, no preamble."#,
    );

    let req = CompletionRequest {
        prompt,
        model: None,
        max_tokens: Some(400),
        chunk_id: None,
        kind: "corpus".to_string(),
        pass: "summarize".to_string(),
        ..Default::default()
    };

    let response = llm.complete(req).await?;
    let text = response.text.trim().to_string();

    if text.is_empty() || text == "[dry-run]" {
        Ok(Some(format!("[auto] Repository {corpus_id} index.")))
    } else {
        Ok(Some(text))
    }
}

// ── Helpers ──────────────────────────────────────────────────────────────────

/// Human-readable language name for prompts, from the chunk's persisted
/// language (or path/shebang detection for rows that predate it).
fn detect_language_from_chunk(chunk: &Chunk) -> String {
    let label = languages::language_of_chunk(chunk).map(|d| d.label);
    label
        .and_then(display_name)
        .unwrap_or("unknown")
        .to_string()
}

/// Display name for a persisted language label.  Every label in
/// [`languages::all_labels`] must have an entry (enforced by a test).
fn display_name(label: &str) -> Option<&'static str> {
    Some(match label {
        "rust" => "Rust",
        "typescript" => "TypeScript",
        "javascript" => "JavaScript",
        "python" => "Python",
        "go" => "Go",
        "c" => "C",
        "php" => "PHP",
        "dart" => "Dart",
        "bash" => "Bash",
        "make" => "Make",
        "vue" => "Vue",
        "ruby" => "Ruby",
        "perl" => "Perl",
        "dockerfile" => "Dockerfile",
        "caddyfile" => "Caddyfile",
        "procfile" => "Procfile",
        "text" => "Text",
        _ => return None,
    })
}

fn extract_symbol_from_location(path: &str) -> String {
    if let Some(idx) = path.find('#') {
        path[idx + 1..].to_string()
    } else {
        // No symbol: use the filename.
        path.rsplit('/').next().unwrap_or(path).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_registered_language_label_has_a_display_name() {
        for label in languages::all_labels() {
            assert!(
                display_name(label).is_some(),
                "language label {label:?} has no display name in summarizer::display_name"
            );
        }
    }

    /// Records the `model` field of every request so tests can assert the
    /// summariser leaves model choice to the (tier-resolved) provider.
    struct RecordingLlm(std::sync::Mutex<Vec<Option<String>>>);

    #[async_trait::async_trait]
    impl LlmProvider for RecordingLlm {
        async fn complete(
            &self,
            req: CompletionRequest,
        ) -> callimachus_llm::error::Result<callimachus_llm::CompletionResponse> {
            self.0.lock().unwrap().push(req.model);
            Ok(callimachus_llm::CompletionResponse {
                text: "summary".into(),
                input_tokens: 0,
                output_tokens: 0,
                model_used: "x".into(),
            })
        }
        fn name(&self) -> &str {
            "recording"
        }
        fn supports_parallel(&self) -> bool {
            true
        }
        fn usage(&self) -> callimachus_llm::ProviderUsage {
            Default::default()
        }
        fn reset_usage(&self) {}
    }

    #[tokio::test]
    async fn summary_requests_carry_no_model_override() {
        use callimachus_adapter_contract::Location;
        let llm = RecordingLlm(Default::default());
        let chunk = |kind: &str| {
            Chunk::new(
                "c".into(),
                None,
                kind.into(),
                Location::new("c", "src/lib.rs::foo"),
                "fn foo() {}".into(),
            )
        };
        summarize_chunk(&chunk("function"), &ExtractedCodeStructure::default(), &llm)
            .await
            .unwrap();
        summarize_file(&chunk("file"), &llm).await.unwrap();
        let seen = llm.0.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen.iter().all(Option::is_none), "{seen:?}");
    }
}
