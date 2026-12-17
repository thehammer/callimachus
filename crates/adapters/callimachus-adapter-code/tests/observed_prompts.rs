//! The code adapter's prompts in `observed` grounding: when the grounding block
//! carries observation lines the prompt gains one sentence telling the model
//! how to use them; otherwise prompts are what they always were.
//!
//! The world is the fictional `toy16` fixture shared with the core tests, plus
//! a hand-built knowledge-base snapshot; the LLM is a recording provider.

#[path = "../../../callimachus-core/tests/common/grounding_fixture.rs"]
mod fixture;
#[path = "../../../callimachus-core/tests/common/recording_provider.rs"]
mod recording;
#[path = "../../../callimachus-core/tests/common/observed_snapshot.rs"]
mod snap;

use std::sync::Arc;

use callimachus_adapter_code::CodeAdapter;
use callimachus_adapter_code::summarizer::{
    GROUNDING_INSTRUCTION, OBSERVED_INSTRUCTION, OBSERVED_MARKER, grounding_instruction,
};
use callimachus_core::indexing::grounding::GroundingMode;
use callimachus_core::indexing::observations::SUBHEADER;
use callimachus_core::indexing::pipeline::{IndexOptions, IndexPipeline};
use callimachus_core::storage::SqliteBackend;
use callimachus_core::types::Pass;
use fixture::*;
use recording::RecordingProvider;
use snap::{R, Snap};

const OBSERVED_SENTENCE: &str = "Lines under 'Observed in recorded runs' come from executing the program; prefer them over guesses about when the routine runs, and do not claim behaviour for blocks listed as never reached.";

// ── the sentence and its trigger ─────────────────────────────────────────────

#[test]
fn the_observation_sub_header_starts_with_the_marker_the_adapter_looks_for() {
    assert!(
        SUBHEADER.starts_with(OBSERVED_MARKER),
        "{SUBHEADER:?} vs {OBSERVED_MARKER:?}"
    );
}

#[test]
fn the_sentence_is_the_documented_one() {
    assert_eq!(OBSERVED_INSTRUCTION, OBSERVED_SENTENCE);
}

#[test]
fn no_block_adds_no_instruction() {
    assert_eq!(grounding_instruction(None), "");
    assert_eq!(grounding_instruction(Some("")), "");
    assert_eq!(grounding_instruction(Some("  \n")), "");
}

#[test]
fn a_fact_only_block_adds_only_the_old_instruction() {
    let block = format!("{HEADER}\n- calls FUN_00001000 = decompress a blob into RAM (confirmed)");
    assert_eq!(
        grounding_instruction(Some(&block)),
        format!("\n{GROUNDING_INSTRUCTION}")
    );
}

#[test]
fn a_block_with_observations_adds_the_sentence_after_the_old_instruction() {
    let facts = format!("{HEADER}\n- calls FUN_00001000 = decompress a blob into RAM (confirmed)");
    let section =
        format!("{SUBHEADER}\n- blocks: 1 of 2 reached; never reached: 0x004010-0x00401f");
    let expected = format!("\n{GROUNDING_INSTRUCTION} {OBSERVED_SENTENCE}");
    assert_eq!(
        grounding_instruction(Some(&format!("{facts}\n{section}"))),
        expected
    );
    // With no fact lines the block is the section alone.
    assert_eq!(grounding_instruction(Some(&section)), expected);
}

#[test]
fn the_marker_must_start_a_line_of_the_block() {
    // A fact line that merely mentions the words is not a sub-header.
    let block = format!("{HEADER}\n- note: Observed in recorded runs, nothing else (confirmed)");
    assert_eq!(
        grounding_instruction(Some(&block)),
        format!("\n{GROUNDING_INSTRUCTION}")
    );
}

// ── prompts of the three passes ──────────────────────────────────────────────

async fn run(db: &Arc<SqliteBackend>, llm: &Arc<RecordingProvider>, mode: Option<GroundingMode>) {
    IndexPipeline {
        db: db.clone(),
        adapter: Arc::new(CodeAdapter::new()),
        llm: llm.clone(),
        embedder: None,
    }
    .run(
        &game_corpus(db),
        IndexOptions {
            passes: vec![Pass::Summarize, Pass::Purpose, Pass::Contract],
            concurrency: Some(2),
            grounding: mode,
            ..IndexOptions::default()
        },
    )
    .await
    .unwrap();
}

/// `(pass, prompt)` of the summarize, purpose and contract prompts for `name`.
fn prompts_for(llm: &RecordingProvider, name: &str) -> [(&'static str, String); 3] {
    [
        (
            "summarize",
            llm.prompt("summarize", &format!("Symbol: {name}")),
        ),
        ("purpose", llm.prompt("purpose", &format!("Entity: {name}"))),
        (
            "contract",
            llm.prompt("contract", &format!("Entity: {name}")),
        ),
    ]
}

/// The toy world with a snapshot that observed `FUN_00004000`.
fn observed_world() -> Arc<SqliteBackend> {
    let db = toy_world();
    Snap::new(GAME, &["play"])
        .routine(
            R::new(FUNC, 0x4000)
                .blocks(&[(0x4000, 0x400f, true), (0x4010, 0x401f, false)])
                .states(&["play"]),
        )
        .store(db.as_ref());
    db
}

#[tokio::test]
async fn observed_prompts_carry_the_lines_and_the_sentence_in_all_three_passes() {
    let db = observed_world();
    let llm = Arc::new(RecordingProvider::new());
    run(&db, &llm, Some(GroundingMode::Observed)).await;

    for (pass, prompt) in prompts_for(&llm, FUNC) {
        assert!(prompt.contains(HEADER), "{pass}");
        assert!(prompt.contains(SUBHEADER), "{pass}");
        assert!(
            prompt.contains("- blocks: 1 of 2 reached; never reached: 0x004010-0x00401f"),
            "{pass}\n{prompt}"
        );
        assert!(
            prompt.contains(&format!("{INSTRUCTION} {OBSERVED_SENTENCE}")),
            "{pass}: the sentence follows the verified-names instruction\n{prompt}"
        );
        // The observation lines sit with the block, before the code.
        assert!(
            prompt.find(SUBHEADER).unwrap() < prompt.find("<code>").unwrap(),
            "{pass}"
        );
        // Observed is full plus lines: fields are still named in the code.
        assert!(
            prompt[prompt.find("<code>").unwrap()..].contains("unaff_A2->x"),
            "{pass}"
        );
    }
}

#[tokio::test]
async fn the_default_mode_of_a_corpus_with_a_snapshot_gives_the_same_prompts() {
    let db = observed_world();
    let llm = Arc::new(RecordingProvider::new());
    run(&db, &llm, None).await;
    for (pass, prompt) in prompts_for(&llm, FUNC) {
        assert!(prompt.contains(OBSERVED_SENTENCE), "{pass}");
    }
}

#[tokio::test]
async fn full_prompts_have_no_sentence_and_are_the_same_with_or_without_a_snapshot() {
    let with_snapshot = observed_world();
    let llm_a = Arc::new(RecordingProvider::new());
    run(&with_snapshot, &llm_a, Some(GroundingMode::Full)).await;

    let plain = toy_world();
    let llm_b = Arc::new(RecordingProvider::new());
    run(&plain, &llm_b, Some(GroundingMode::Full)).await;

    let a = prompts_for(&llm_a, FUNC);
    let b = prompts_for(&llm_b, FUNC);
    for ((pass, with), (_, without)) in a.iter().zip(b.iter()) {
        assert_eq!(with, without, "{pass}: byte for byte");
        assert!(with.contains(INSTRUCTION), "{pass}");
        assert!(!with.contains(OBSERVED_MARKER), "{pass}");
        assert!(!with.contains("never reached"), "{pass}");
    }
}

#[tokio::test]
async fn facts_prompts_never_get_the_sentence_either() {
    let db = observed_world();
    let llm = Arc::new(RecordingProvider::new());
    run(&db, &llm, Some(GroundingMode::Facts)).await;
    for (pass, prompt) in prompts_for(&llm, FUNC) {
        assert!(prompt.contains(INSTRUCTION), "{pass}");
        assert!(!prompt.contains(OBSERVED_MARKER), "{pass}");
    }
}

#[tokio::test]
async fn a_routine_the_snapshot_does_not_know_keeps_the_old_instruction_only() {
    let db = toy_world();
    // A snapshot of some other routine: FUN_00004000 has facts, no lines.
    Snap::new(GAME, &[])
        .routine(R::new("FUN_00001000", 0x1000).blocks(&[(0x1000, 0x100f, true)]))
        .store(db.as_ref());
    let llm = Arc::new(RecordingProvider::new());
    run(&db, &llm, Some(GroundingMode::Observed)).await;

    for (pass, prompt) in prompts_for(&llm, FUNC) {
        assert!(prompt.contains(INSTRUCTION), "{pass}");
        assert!(!prompt.contains(OBSERVED_MARKER), "{pass}");
        assert!(!prompt.contains(OBSERVED_SENTENCE), "{pass}");
    }
}

#[tokio::test]
async fn a_routine_with_observations_and_no_facts_still_gets_the_sentence() {
    let db = bare_game();
    let src = "pub fn tick(frame: u32) -> u32 {\n    frame.wrapping_add(1)\n}\n";
    add_function_in_language(db.as_ref(), "tick", None, src, "rust");
    Snap::new(GAME, &[])
        .routine(R::new("tick", 0x1000).blocks(&[(0x1000, 0x100f, false)]))
        .store(db.as_ref());
    let llm = Arc::new(RecordingProvider::new());
    run(&db, &llm, None).await;

    for (pass, prompt) in prompts_for(&llm, "tick") {
        assert!(prompt.contains(SUBHEADER), "{pass}");
        assert!(
            !prompt.contains(HEADER),
            "{pass}: no fact lines, so no fact header"
        );
        assert!(
            prompt.contains(&format!("{INSTRUCTION} {OBSERVED_SENTENCE}")),
            "{pass}\n{prompt}"
        );
    }
}
