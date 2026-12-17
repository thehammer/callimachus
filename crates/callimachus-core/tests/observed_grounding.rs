//! Behavioural tests for the `observed` grounding mode: what the verified-
//! context block says about a routine once recorded evidence runs exist (the
//! observation section), when `observed` is the default mode, and that the
//! older modes (`none`, `facts`, `full`) are untouched by a snapshot.
//!
//! The snapshots are hand-built (see `common/observed_snapshot.rs`) so each
//! test controls exactly what the "runs" showed. Fictional platform `toy16`.

#[path = "common/grounding_fixture.rs"]
mod fixture;
#[path = "common/observed_snapshot.rs"]
mod snap;

use std::sync::Arc;

use callimachus_adapter_contract::FieldName;
use callimachus_core::adapter::{
    DiscoveredSource, EntityMerge, ExtractedSemantic, ExtractedStructure, LocationRef,
    SourceAdapter,
};
use callimachus_core::indexing::grounding::{
    Grounding, GroundingContext, GroundingMode, HEADER as CORE_HEADER, MAX_CHARS, build,
};
use callimachus_core::indexing::observations::{
    MAX_OBSERVATION_LINES, OBSERVATION_BUDGET, SUBHEADER,
};
use callimachus_core::storage::{SqliteBackend, StorageBackend};
use callimachus_core::types::{Chunk, Entity};
use callimachus_llm::LlmProvider;
use fixture::*;
use sha2::{Digest, Sha256};
use snap::{R, Snap, resolved_run, unresolved_run};

const SECTION_HEADER: &str = "Observed in recorded runs (absence is not proof):";

// ── a tiny adapter that annotates C like the code adapter does ──────────────

struct Annotating;

#[async_trait::async_trait]
impl SourceAdapter for Annotating {
    fn kind(&self) -> &str {
        "code"
    }
    fn version(&self) -> &str {
        "0.1.0"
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
    fn format_location(&self, c: &Chunk) -> String {
        c.location.path.clone()
    }
    fn parse_location(&self, uri: &str) -> anyhow::Result<LocationRef> {
        Ok(LocationRef {
            corpus_id: GAME.into(),
            path: uri.into(),
        })
    }
    fn annotate_source(&self, content: &str, language: &str, fields: &[FieldName]) -> String {
        if language != "c" {
            return content.to_string();
        }
        let mut out = content.to_string();
        for f in fields {
            out = out.replace(
                &format!("*(short *)({} + 0x{:x})", f.base, f.offset),
                &format!("{}->{}", f.base, f.field),
            );
        }
        out
    }
}

// ── helpers ──────────────────────────────────────────────────────────────────

fn ctx(
    db: &Arc<SqliteBackend>,
    requested: Option<GroundingMode>,
) -> Result<GroundingContext, callimachus_core::CalError> {
    GroundingContext::load(
        db.clone(),
        &game_corpus(db),
        Arc::new(Annotating),
        requested,
    )
}

fn source_of(name: &str) -> String {
    format!("void {name}(void)\n{{\n  return;\n}}\n")
}

/// A game corpus with one function entity (and its source chunk) per name.
fn world(functions: &[(&str, u64)]) -> Arc<SqliteBackend> {
    let db = bare_game();
    for (name, addr) in functions {
        add_function_with_source(db.as_ref(), name, Some(*addr), &source_of(name));
    }
    db
}

fn entity(db: &Arc<SqliteBackend>, name: &str) -> Entity {
    db.entity_get_by_id(&format!("{GAME}:{}", name.to_lowercase()))
        .unwrap()
        .unwrap_or_else(|| panic!("no entity {name}"))
}

/// Ground `name` in `observed` mode against the corpus's stored snapshot.
fn observed(db: &Arc<SqliteBackend>, name: &str) -> Grounding {
    let e = entity(db, name);
    ctx(db, Some(GroundingMode::Observed))
        .unwrap()
        .build_for(&e, &source_of(name))
        .unwrap()
}

/// The whole block expected for an entity with no fact lines.
fn section(lines: &[&str]) -> String {
    let mut out = String::from(SECTION_HEADER);
    for l in lines {
        out.push('\n');
        out.push_str(l);
    }
    out
}

/// The documented grounding hash: block, annotated source and mode name, plus
/// a digest of the entity's own source when anything is grounded.
fn expected_hash(block: &str, annotated: Option<&str>, mode: &str, content: &str) -> String {
    let mut h = Sha256::new();
    h.update(block.as_bytes());
    h.update(annotated.unwrap_or("").as_bytes());
    h.update(mode.as_bytes());
    if !block.is_empty() || annotated.is_some() {
        h.update(b"\0code:");
        h.update(Sha256::digest(content.as_bytes()));
    }
    hex::encode(h.finalize())
}

const THREE_BLOCKS: [(u64, u64, bool); 3] = [
    (0x5000, 0x5009, true),
    (0x500a, 0x5013, true),
    (0x5014, 0x501f, false),
];

// ── the lines ────────────────────────────────────────────────────────────────

#[test]
fn a_routine_reached_in_two_named_states_with_two_of_three_blocks() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    Snap::new(GAME, &["play", "respawn-pre-roll"])
        .routine(
            R::new("FUN_00005000", 0x5000)
                .blocks(&THREE_BLOCKS)
                // The snapshot may list the states in any order.
                .states(&["respawn-pre-roll", "play"]),
        )
        .store(db.as_ref());

    let g = observed(&db, "FUN_00005000");

    assert_eq!(
        g.block,
        section(&[
            "- observed running in states: play, respawn-pre-roll",
            "- blocks: 2 of 3 reached; never reached: 0x005014-0x00501f",
        ])
    );
    assert_eq!(g.annotated_content, None);
    assert!(!g.is_empty());
    assert_eq!(g.block_opt(), Some(g.block.as_str()));
}

#[test]
fn a_static_only_routine_is_said_never_to_have_run_and_keeps_only_its_topics() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    Snap::new(GAME, &["play"])
        .routine(
            R::new("FUN_00005000", 0x5000)
                .blocks(&[(0x5000, 0x5009, false), (0x500a, 0x5013, false)])
                // Even if the snapshot carried these, an unreached routine
                // has no states, block coverage, callers or dispatch to show.
                .entered_from(&[0x2004])
                .topics(&[("weapons", "fact")]),
        )
        .routine(R::new("FUN_00002000", 0x2000).ranges(&[(0x2000, 0x20ff)]))
        .table(0x2188, &[Some(0x5000)], &[0])
        .store(db.as_ref());

    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&[
            "- never observed running in any recorded run",
            "- topics: weapons (by fact)",
        ])
    );
}

#[test]
fn a_static_only_routine_without_topics_gets_just_the_never_observed_line() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    Snap::new(GAME, &[])
        .routine(R::new("FUN_00005000", 0x5000).blocks(&[(0x5000, 0x5009, false)]))
        .store(db.as_ref());
    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&["- never observed running in any recorded run"])
    );
}

#[test]
fn a_routine_that_ran_only_outside_the_named_states_says_so() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    Snap::new(GAME, &["play"])
        .routine(R::new("FUN_00005000", 0x5000).blocks(&[(0x5000, 0x5009, true)]))
        .store(db.as_ref());
    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&[
            "- observed running in no named state",
            "- blocks: 1 of 1 reached",
        ])
    );
}

#[test]
fn without_named_states_in_the_config_the_state_line_is_omitted() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    Snap::new(GAME, &[])
        .routine(R::new("FUN_00005000", 0x5000).blocks(&THREE_BLOCKS))
        .store(db.as_ref());
    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&["- blocks: 2 of 3 reached; never reached: 0x005014-0x00501f"])
    );
}

#[test]
fn when_every_block_was_reached_the_line_has_no_never_reached_part() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    Snap::new(GAME, &[])
        .routine(R::new("FUN_00005000", 0x5000).run_of_blocks(0x5000, 3, |_| true))
        .store(db.as_ref());
    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&["- blocks: 3 of 3 reached"])
    );
}

#[test]
fn adjacent_unreached_blocks_are_one_range() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    Snap::new(GAME, &[])
        .routine(
            // reached, gap, gap (adjacent to the first gap), reached, gap
            R::new("FUN_00005000", 0x5000).blocks(&[
                (0x5000, 0x500f, true),
                (0x5010, 0x501f, false),
                (0x5020, 0x502f, false),
                (0x5030, 0x503f, true),
                (0x5050, 0x505f, false),
            ]),
        )
        .store(db.as_ref());
    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&["- blocks: 2 of 5 reached; never reached: 0x005010-0x00502f, 0x005050-0x00505f"])
    );
}

#[test]
fn a_routine_known_only_as_pseudo_blocks_gets_no_block_line() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    Snap::new(GAME, &["play"])
        .routine(
            R::new("FUN_00005000", 0x5000)
                .blocks(&[(0x5000, 0x50ff, true)])
                .pseudo()
                .states(&["play"]),
        )
        .store(db.as_ref());
    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&["- observed running in states: play"])
    );
}

#[test]
fn addresses_above_24_bits_print_with_eight_digits() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    Snap::new(GAME, &[])
        .routine(R::new("FUN_00005000", 0x5000).blocks(&[
            (0x1_0000_0000, 0x1_0000_000f, true),
            (0x1_0000_0010, 0x1_0000_001f, false),
        ]))
        .store(db.as_ref());
    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&["- blocks: 1 of 2 reached; never reached: 0x100000010-0x10000001f"])
    );
}

/// The example from `docs/knowledge-base.md`, with the lists in the order the
/// rules give (callers by address, topics by name).
fn full_example_snapshot() -> Snap {
    let target = R::new("FUN_00003000", 0x3000)
        .ranges(&[(0x3000, 0x30ff)])
        .blocks(&[
            (0x3000, 0x300f, true),
            (0x3010, 0x301f, true),
            (0x3020, 0x302f, false),
            (0x3030, 0x303f, true),
            (0x3040, 0x304f, true),
            (0x3050, 0x305f, true),
            (0x3060, 0x306f, false),
            (0x3070, 0x307f, true),
            (0x3080, 0x308f, true),
        ])
        .states(&["respawn-pre-roll", "play"])
        // Two edges in from FUN_00002158 and one from FUN_000004c2; the second
        // and third are instruction addresses inside the callers.
        .entered_from(&[0x2170, 0x2174, 0x04d0])
        .topics(&[("weapons", "fact"), ("pickups", "edge")]);
    Snap::new(GAME, &["play", "respawn-pre-roll"])
        .routine(R::new("FUN_000004c2", 0x04c2).ranges(&[(0x04c2, 0x04ff)]))
        .routine(R::new("FUN_00002158", 0x2158).ranges(&[(0x2158, 0x21ff)]))
        .routine(target)
        .table(
            0x2188,
            &[
                Some(0x3000),
                Some(0x3000),
                Some(0x3000),
                Some(0x3000),
                Some(0x9000),
            ],
            &[0, 1, 2, 3, 4],
        )
}

#[test]
fn every_kind_of_line_appears_in_order_for_a_routine_with_all_of_them() {
    let db = world(&[("FUN_00003000", 0x3000)]);
    full_example_snapshot().store(db.as_ref());

    let g = observed(&db, "FUN_00003000");

    assert_eq!(
        g.block,
        section(&[
            "- observed running in states: play, respawn-pre-roll",
            "- blocks: 7 of 9 reached; never reached: 0x003020-0x00302f, 0x003060-0x00306f",
            "- entered from routines: FUN_000004c2 (0x0004c2), FUN_00002158 (0x002158)",
            "- dispatched through table 0x002188 (indices observed: 0-3)",
            "- topics: pickups (by edge), weapons (by fact)",
        ])
    );
    assert!(MAX_OBSERVATION_LINES >= 5 && g.block.lines().count() <= 1 + MAX_OBSERVATION_LINES);
}

#[test]
fn entities_the_snapshot_does_not_know_get_no_observation_section() {
    let db = world(&[("FUN_00003000", 0x3000), ("FUN_00009000", 0x9000)]);
    full_example_snapshot().store(db.as_ref());

    let g = observed(&db, "FUN_00009000");

    assert_eq!(g.block, "");
    assert!(g.is_empty());
    assert_eq!(
        g.artifact_hash(),
        "",
        "ungrounded entities keep the empty hash"
    );
}

#[test]
fn the_lines_never_carry_frame_numbers_run_ids_or_counts() {
    let db = world(&[("FUN_00003000", 0x3000)]);
    let mut s = full_example_snapshot().build();
    // Make the run-specific numbers recognisable.
    s.runs[0].id = "run-zq9".into();
    s.runs[0].frames = 123_457;
    for r in &mut s.routines {
        r.runs = 424_242;
        for e in &mut r.entered_from {
            e.run = "run-zq9".into();
            e.frame = 987_654;
        }
    }
    snap::store_snapshot(db.as_ref(), &s);

    let g = observed(&db, "FUN_00003000");

    for needle in ["run-zq9", "123457", "424242", "987654", "frame", "run "] {
        assert!(!g.block.contains(needle), "{needle:?} in\n{}", g.block);
    }
}

// ── truncation ───────────────────────────────────────────────────────────────

#[test]
fn more_than_four_unreached_ranges_show_four_and_count_the_rest() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    // Blocks alternate reached/unreached: 7 unreached ranges, none adjacent.
    Snap::new(GAME, &[])
        .routine(R::new("FUN_00005000", 0x5000).run_of_blocks(0x5000, 15, |i| i % 2 == 0))
        .store(db.as_ref());

    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&[
            "- blocks: 8 of 15 reached; never reached: 0x005010-0x00501f, 0x005030-0x00503f, 0x005050-0x00505f, 0x005070-0x00507f and 3 more"
        ])
    );
}

#[test]
fn exactly_four_unreached_ranges_are_all_shown_without_a_remainder() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    Snap::new(GAME, &[])
        .routine(R::new("FUN_00005000", 0x5000).run_of_blocks(0x5000, 9, |i| i % 2 == 0))
        .store(db.as_ref());
    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&[
            "- blocks: 5 of 9 reached; never reached: 0x005010-0x00501f, 0x005030-0x00503f, 0x005050-0x00505f, 0x005070-0x00507f"
        ])
    );
}

fn caller_names() -> Vec<(String, u64)> {
    (0..7u64)
        .map(|i| (format!("FUN_caller{i}"), 0x1000 + i * 0x100))
        .collect()
}

fn routine_with_callers(froms: &[u64], callers: &[(String, u64)]) -> Snap {
    let mut s = Snap::new(GAME, &[]).routine(
        R::new("FUN_00005000", 0x5000)
            .blocks(&[(0x5000, 0x5009, true)])
            .entered_from(froms),
    );
    for (name, addr) in callers {
        s = s.routine(R::new(name, *addr).ranges(&[(*addr, addr + 0xff)]));
    }
    s
}

#[test]
fn more_than_four_entering_routines_show_four_by_address_and_count_the_rest() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    let callers = caller_names();
    // Instruction addresses inside the seven callers, given out of order.
    let froms: Vec<u64> = [5u64, 0, 6, 2, 4, 1, 3]
        .iter()
        .map(|&i| 0x1000 + i * 0x100 + 0x24)
        .collect();
    routine_with_callers(&froms, &callers).store(db.as_ref());

    let g = observed(&db, "FUN_00005000");

    assert_eq!(
        g.block,
        section(&[
            "- blocks: 1 of 1 reached",
            "- entered from routines: FUN_caller0 (0x001000), FUN_caller1 (0x001100), FUN_caller2 (0x001200), FUN_caller3 (0x001300) and 3 more",
        ])
    );
    assert!(
        !g.block.contains("0x001024"),
        "instruction addresses are never shown"
    );
}

#[test]
fn a_caller_is_listed_once_however_many_of_its_instructions_enter_the_routine() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    let callers = vec![("FUN_caller0".to_string(), 0x1000u64)];
    routine_with_callers(&[0x1004, 0x1008, 0x1010], &callers).store(db.as_ref());
    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&[
            "- blocks: 1 of 1 reached",
            "- entered from routines: FUN_caller0 (0x001000)",
        ])
    );
}

#[test]
fn the_routine_itself_and_unresolvable_sources_are_not_listed_as_callers() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    let callers = vec![("FUN_caller0".to_string(), 0x1000u64)];
    // 0x5004 is inside the routine itself; 0xdead00 is in no routine.
    routine_with_callers(&[0x5004, 0xdead00, 0x1004], &callers).store(db.as_ref());
    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&[
            "- blocks: 1 of 1 reached",
            "- entered from routines: FUN_caller0 (0x001000)",
        ])
    );
}

#[test]
fn a_routine_entered_only_from_itself_or_from_nowhere_has_no_entered_line() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    routine_with_callers(&[0x5004, 0xdead00], &[]).store(db.as_ref());
    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&["- blocks: 1 of 1 reached"])
    );
}

#[test]
fn a_caller_is_found_by_its_block_extents_when_no_range_holds_the_source() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    // The caller's declared range is elsewhere; only its block holds 0x6104.
    Snap::new(GAME, &[])
        .routine(
            R::new("FUN_00005000", 0x5000)
                .blocks(&[(0x5000, 0x5009, true)])
                .entered_from(&[0x6104]),
        )
        .routine(
            R::new("FUN_00006000", 0x6000)
                .ranges(&[(0x6000, 0x600f)])
                .blocks(&[(0x6100, 0x610f, true)]),
        )
        .store(db.as_ref());
    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&[
            "- blocks: 1 of 1 reached",
            "- entered from routines: FUN_00006000 (0x006000)",
        ])
    );
}

// ── dispatch ─────────────────────────────────────────────────────────────────

#[test]
fn dispatch_lists_only_the_observed_indices_where_the_routine_is_the_target() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    let me = Some(0x5000);
    let other = Some(0x9000);
    Snap::new(GAME, &[])
        .routine(R::new("FUN_00005000", 0x5000).blocks(&[(0x5000, 0x5009, true)]))
        .table(
            0x2188,
            //        0   1      2   3      4   5   6      7
            &[me, other, me, other, other, me, me, None],
            // index 4 was observed but targets another routine; index 7 is
            // undecodable; index 1 is a different routine; every listed
            // index is a target of this routine.
            &[0, 1, 2, 4, 5, 6, 7],
        )
        .store(db.as_ref());
    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&[
            "- blocks: 1 of 1 reached",
            "- dispatched through table 0x002188 (indices observed: 0, 2, 5-6)",
        ])
    );
}

#[test]
fn a_target_index_that_was_never_dispatched_does_not_count_and_a_table_without_hits_is_omitted() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    Snap::new(GAME, &[])
        .routine(R::new("FUN_00005000", 0x5000).blocks(&[(0x5000, 0x5009, true)]))
        // The routine is the target at index 1, which was never dispatched.
        .table(0x2188, &[Some(0x9000), Some(0x5000)], &[0])
        .store(db.as_ref());
    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&["- blocks: 1 of 1 reached"])
    );
}

#[test]
fn several_tables_are_joined_with_semicolons_and_more_than_three_are_counted() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    let t = &[Some(0x5000)];
    Snap::new(GAME, &[])
        .routine(R::new("FUN_00005000", 0x5000).blocks(&[(0x5000, 0x5009, true)]))
        .table(0x2188, t, &[0])
        .table(0x21a0, t, &[0])
        .table(0x21c0, t, &[0])
        .table(0x21e0, t, &[0])
        .table(0x2200, t, &[0])
        .store(db.as_ref());
    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&[
            "- blocks: 1 of 1 reached",
            "- dispatched through table 0x002188 (indices observed: 0); table 0x0021a0 (indices observed: 0); table 0x0021c0 (indices observed: 0) and 2 more",
        ])
    );
}

#[test]
fn exactly_two_tables_are_both_shown() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    Snap::new(GAME, &[])
        .routine(R::new("FUN_00005000", 0x5000).blocks(&[(0x5000, 0x5009, true)]))
        .table(0x2188, &[Some(0x5000)], &[0])
        .table(0x21a0, &[None, Some(0x5000)], &[1])
        .store(db.as_ref());
    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&[
            "- blocks: 1 of 1 reached",
            "- dispatched through table 0x002188 (indices observed: 0); table 0x0021a0 (indices observed: 1)",
        ])
    );
}

// ── topics ───────────────────────────────────────────────────────────────────

#[test]
fn topics_are_sorted_by_name_with_their_basis() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    Snap::new(GAME, &[])
        .routine(
            R::new("FUN_00005000", 0x5000)
                .blocks(&[(0x5000, 0x5009, true)])
                .topics(&[("weapons", "fact"), ("audio", "edge"), ("pickups", "edge")]),
        )
        .store(db.as_ref());
    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&[
            "- blocks: 1 of 1 reached",
            "- topics: audio (by edge), pickups (by edge), weapons (by fact)",
        ])
    );
}

// ── the section budget ───────────────────────────────────────────────────────

/// A routine entered from four routines whose names have the given lengths,
/// with a state line, a block line, and (after the entered line) a short
/// topics line. Without the entered line the section is 109 characters.
fn long_name_world(lengths: [usize; 4]) -> (Arc<SqliteBackend>, Vec<String>) {
    let db = world(&[("FUN_00005000", 0x5000)]);
    let names: Vec<String> = lengths
        .iter()
        .zip(['a', 'b', 'c', 'd'])
        .map(|(&n, c)| format!("{c}{}", "x".repeat(n - 1)))
        .collect();
    let mut s = Snap::new(GAME, &["play"]).routine(
        R::new("FUN_00005000", 0x5000)
            .run_of_blocks(0x5000, 3, |_| true)
            .states(&["play"])
            .entered_from(&[0x1004, 0x1104, 0x1204, 0x1304])
            .topics(&[("weapons", "fact")]),
    );
    for (i, name) in names.iter().enumerate() {
        let a = 0x1000 + i as u64 * 0x100;
        s = s.routine(R::new(name, a).ranges(&[(a, a + 0xff)]));
    }
    s.store(db.as_ref());
    (db, names)
}

fn entered_line(names: &[String]) -> String {
    let shown: Vec<String> = names
        .iter()
        .enumerate()
        .map(|(i, n)| format!("{n} (0x{:06x})", 0x1000 + i * 0x100))
        .collect();
    format!("- entered from routines: {}", shown.join(", "))
}

#[test]
fn a_line_that_would_overflow_the_800_character_budget_and_every_later_line_is_dropped() {
    // Four 160-character names: the entered line alone is 715 characters.
    let (db, names) = long_name_world([160; 4]);
    assert!(
        SECTION_HEADER.len()
            + 1
            + "- observed running in states: play".len()
            + 1
            + "- blocks: 3 of 3 reached".len()
            + 1
            + entered_line(&names).len()
            > OBSERVATION_BUDGET
    );

    let g = observed(&db, "FUN_00005000");

    // The short topics line after it is dropped too, though it would fit.
    assert_eq!(
        g.block,
        section(&[
            "- observed running in states: play",
            "- blocks: 3 of 3 reached",
        ])
    );
    assert!(g.block.len() <= OBSERVATION_BUDGET);
}

#[test]
fn a_section_of_exactly_800_characters_is_kept_and_one_more_is_not() {
    // Names summing to 615 characters make the section exactly 800 with the
    // entered line, and no room left for the topics line after it.
    let (db, names) = long_name_world([153, 154, 154, 154]);
    let g = observed(&db, "FUN_00005000");
    assert_eq!(OBSERVATION_BUDGET, 800);
    assert_eq!(
        g.block,
        section(&[
            "- observed running in states: play",
            "- blocks: 3 of 3 reached",
            &entered_line(&names),
        ])
    );
    assert_eq!(g.block.len(), 800);

    // One character more: the entered line (and the topics after it) go.
    let (db, _) = long_name_world([154, 154, 154, 154]);
    let g = observed(&db, "FUN_00005000");
    assert_eq!(
        g.block,
        section(&[
            "- observed running in states: play",
            "- blocks: 3 of 3 reached",
        ])
    );
}

#[test]
fn a_line_longer_than_the_whole_budget_is_dropped_but_the_lines_before_it_stay() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    let long = "t".repeat(OBSERVATION_BUDGET);
    Snap::new(GAME, &[])
        .routine(
            R::new("FUN_00005000", 0x5000)
                .topics(&[(long.as_str(), "fact")])
                .reached(false),
        )
        .store(db.as_ref());
    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&["- never observed running in any recorded run"])
    );
}

#[test]
fn when_not_even_the_first_line_fits_the_budget_there_is_no_section_and_no_hash() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    // A reached routine with no block list, no named states and no callers:
    // the topics line is its only line, and it is too long.
    let long = "t".repeat(OBSERVATION_BUDGET);
    Snap::new(GAME, &[])
        .routine(
            R::new("FUN_00005000", 0x5000)
                .topics(&[(long.as_str(), "fact")])
                .reached(true),
        )
        .store(db.as_ref());
    let g = observed(&db, "FUN_00005000");
    assert_eq!(g.block, "");
    assert!(g.is_empty());
    assert_eq!(g.artifact_hash(), "");
}

#[test]
fn the_section_constants_are_the_documented_ones() {
    assert_eq!(SUBHEADER, SECTION_HEADER);
    assert_eq!(OBSERVATION_BUDGET, 800);
    assert_eq!(MAX_OBSERVATION_LINES, 6);
}

// ── facts and observations together ──────────────────────────────────────────

fn toy_with_snapshot() -> Arc<SqliteBackend> {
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

const FUNC_OBSERVED: &str = "Observed in recorded runs (absence is not proof):\n- observed running in states: play\n- blocks: 1 of 2 reached; never reached: 0x004010-0x00401f";

const FUNC_FACT_LINES: &str = "\
- reads DAT_00a10001 = Version port (reference, confirmed). Variant: region bits 7-6 select 50/60 Hz and language (confirmed)
- writes unaff_A2+0x10 = obj.x: x position, whole pixels (s16, confirmed)
- calls FUN_00001000 = decompress a blob into RAM (confirmed)
- constant 0x2c0 = pickup tile (confirmed)";

#[test]
fn the_observation_section_follows_the_fact_lines_after_a_newline() {
    let db = toy_with_snapshot();
    let e = function_entity(&db);
    let observed_ctx = ctx(&db, Some(GroundingMode::Observed)).unwrap();

    let g = observed_ctx.build_for(&e, FUNC_SOURCE).unwrap();
    let full = build(&observed_ctx, &e, FUNC_SOURCE, GroundingMode::Full).unwrap();

    assert_eq!(full.block, format!("{CORE_HEADER}\n{FUNC_FACT_LINES}"));
    assert_eq!(g.block, format!("{}\n{FUNC_OBSERVED}", full.block));
    // Observed is full plus the lines: the annotated source is the same.
    assert!(g.annotated_content.is_some());
    assert_eq!(g.annotated_content, full.annotated_content);
    // The hash covers the whole block and names the mode.
    assert_ne!(g.hash, full.hash);
    assert_eq!(
        g.hash,
        expected_hash(
            &g.block,
            g.annotated_content.as_deref(),
            "observed",
            FUNC_SOURCE
        )
    );
}

#[test]
fn an_entity_with_facts_the_snapshot_does_not_know_gets_the_full_block_unchanged() {
    let db = toy_world();
    // A snapshot that knows only some other routine.
    Snap::new(GAME, &[])
        .routine(R::new("FUN_00001000", 0x1000).blocks(&[(0x1000, 0x100f, true)]))
        .store(db.as_ref());
    let e = function_entity(&db);
    let c = ctx(&db, Some(GroundingMode::Observed)).unwrap();

    let g = c.build_for(&e, FUNC_SOURCE).unwrap();
    let full = build(&c, &e, FUNC_SOURCE, GroundingMode::Full).unwrap();

    assert_eq!(g.block, full.block);
    assert_eq!(g.annotated_content, full.annotated_content);
    assert_eq!(
        g.hash,
        expected_hash(
            &g.block,
            g.annotated_content.as_deref(),
            "observed",
            FUNC_SOURCE
        ),
        "the hash names the mode even when the block is the same as full's"
    );
}

#[test]
fn with_no_fact_lines_the_block_is_the_observation_section_alone() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    Snap::new(GAME, &[])
        .routine(R::new("FUN_00005000", 0x5000).blocks(&[(0x5000, 0x5009, true)]))
        .store(db.as_ref());
    let g = observed(&db, "FUN_00005000");
    assert!(g.block.starts_with(SECTION_HEADER), "{}", g.block);
    assert!(!g.block.contains(CORE_HEADER));
}

#[test]
fn the_fact_block_keeps_its_2500_character_cap_and_the_section_adds_its_own_on_top() {
    let db = bare_game();
    add_function_with_source(
        db.as_ref(),
        "FUN_00004000",
        Some(0x4000),
        &source_of("FUN_00004000"),
    );
    let f = entity(&db, "FUN_00004000");
    // Twelve long variable facts the function reads: well past 2,500 chars.
    let mut facts = Vec::new();
    for i in 0..12u64 {
        let addr = 0xc0000 + i;
        add_entity(
            db.as_ref(),
            GAME,
            &format!("DAT_{addr:08x}"),
            "variable",
            Some(addr),
        );
        add_edge(
            db.as_ref(),
            &format!("r{i}"),
            &f.id,
            &format!("game:dat_{addr:08x}"),
            "reads",
        );
        facts.push(var_fact(
            &format!("var.v{i}"),
            &format!("{i:02} {}", "w".repeat(270)),
            "confirmed",
            &format!("0x{addr:x}"),
            "wram",
        ));
    }
    import_facts(&db, GAME, facts);
    // Four routines with 140-character names call it: a section of about 780
    // characters, so the whole block must go well past 2,500.
    let callers: Vec<String> = ['a', 'b', 'c', 'd']
        .iter()
        .map(|c| format!("{c}{}", "x".repeat(139)))
        .collect();
    let mut snapshot = Snap::new(GAME, &["play"]).routine(
        R::new("FUN_00004000", 0x4000)
            .blocks(&[(0x4000, 0x400f, true), (0x4010, 0x401f, false)])
            .states(&["play"])
            .entered_from(&[0x1004, 0x1104, 0x1204, 0x1304]),
    );
    for (i, name) in callers.iter().enumerate() {
        let a = 0x1000 + i as u64 * 0x100;
        snapshot = snapshot.routine(R::new(name, a).ranges(&[(a, a + 0xff)]));
    }
    snapshot.store(db.as_ref());
    let c = ctx(&db, Some(GroundingMode::Observed)).unwrap();
    let src = source_of("FUN_00004000");

    let g = c.build_for(&f, &src).unwrap();
    let facts_only = build(&c, &f, &src, GroundingMode::Facts).unwrap();

    // The fact block is capped as before.
    assert!(facts_only.block.chars().count() <= MAX_CHARS);
    assert!(
        facts_only.block.contains("more omitted"),
        "{}",
        facts_only.block
    );
    // The section comes on top, within its own budget.
    let entered: Vec<String> = callers
        .iter()
        .enumerate()
        .map(|(i, n)| format!("{n} (0x{:06x})", 0x1000 + i * 0x100))
        .collect();
    let observed_part = section(&[
        "- observed running in states: play",
        "- blocks: 1 of 2 reached; never reached: 0x004010-0x00401f",
        &format!("- entered from routines: {}", entered.join(", ")),
    ]);
    assert!(observed_part.len() > 700 && observed_part.len() <= OBSERVATION_BUDGET);
    assert_eq!(g.block, format!("{}\n{observed_part}", facts_only.block));
    assert!(g.block.chars().count() > MAX_CHARS);
    assert!(g.block.chars().count() <= MAX_CHARS + 1 + OBSERVATION_BUDGET);
}

// ── the hash ─────────────────────────────────────────────────────────────────

#[test]
fn the_hash_changes_with_a_line_and_not_without_one() {
    let routine = |reached_last: bool| {
        R::new("FUN_00005000", 0x5000)
            .blocks(&[(0x5000, 0x5009, true), (0x500a, 0x5013, reached_last)])
    };
    let hash_for = |reached_last: bool| {
        let db = world(&[("FUN_00005000", 0x5000)]);
        Snap::new(GAME, &[])
            .routine(routine(reached_last))
            .store(db.as_ref());
        observed(&db, "FUN_00005000").hash
    };
    assert_eq!(hash_for(false), hash_for(false), "deterministic");
    assert_ne!(
        hash_for(false),
        hash_for(true),
        "a newly reached block re-keys"
    );
}

// ── the newest snapshot is the one used ──────────────────────────────────────

#[test]
fn the_latest_snapshot_is_the_one_the_lines_come_from() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    let routine =
        |reached: bool| R::new("FUN_00005000", 0x5000).blocks(&[(0x5000, 0x5009, reached)]);
    let mut first = Snap::new(GAME, &[]).routine(routine(true)).build();
    first.input_digest = "digest-one".into();
    snap::store_snapshot(db.as_ref(), &first);
    let mut second = Snap::new(GAME, &[]).routine(routine(false)).build();
    second.input_digest = "digest-two".into();
    snap::store_snapshot(db.as_ref(), &second);

    assert_eq!(
        observed(&db, "FUN_00005000").block,
        section(&["- never observed running in any recorded run"])
    );
}

// ── when observed is the default ─────────────────────────────────────────────

#[test]
fn modes_parse_observed_and_the_error_lists_it() {
    assert_eq!(
        "observed".parse::<GroundingMode>(),
        Ok(GroundingMode::Observed)
    );
    assert_eq!(
        "Observed".parse::<GroundingMode>(),
        Ok(GroundingMode::Observed)
    );
    assert_eq!(GroundingMode::Observed.name(), "observed");
    let err = "bogus".parse::<GroundingMode>().unwrap_err();
    assert!(err.contains("observed"), "{err}");
}

#[test]
fn a_snapshot_with_a_resolved_run_makes_observed_the_default_even_without_facts() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    assert_eq!(ctx(&db, None).unwrap().mode, GroundingMode::None);

    Snap::new(GAME, &[])
        .routine(R::new("FUN_00005000", 0x5000).blocks(&[(0x5000, 0x5009, true)]))
        .store(db.as_ref());

    let c = ctx(&db, None).unwrap();
    assert_eq!(c.mode, GroundingMode::Observed);
    let g = c
        .build_for(&entity(&db, "FUN_00005000"), &source_of("FUN_00005000"))
        .unwrap();
    assert_eq!(g.block, section(&["- blocks: 1 of 1 reached"]));
    assert!(
        c.log_line("purpose")
            .starts_with("[purpose] grounding=observed ")
    );
}

#[test]
fn a_snapshot_with_a_resolved_run_beats_the_facts_rule() {
    let db = toy_world();
    assert_eq!(ctx(&db, None).unwrap().mode, GroundingMode::Full);
    Snap::new(GAME, &[]).store(db.as_ref());
    assert_eq!(ctx(&db, None).unwrap().mode, GroundingMode::Observed);
}

#[test]
fn a_snapshot_whose_runs_are_all_unresolved_leaves_the_old_default_in_place() {
    let only_unresolved =
        || Snap::new(GAME, &[]).runs(vec![unresolved_run("r1"), unresolved_run("r2")]);
    // No facts: none.
    let db = world(&[("FUN_00005000", 0x5000)]);
    only_unresolved().store(db.as_ref());
    assert_eq!(ctx(&db, None).unwrap().mode, GroundingMode::None);
    // Facts: full.
    let db = toy_world();
    only_unresolved().store(db.as_ref());
    assert_eq!(ctx(&db, None).unwrap().mode, GroundingMode::Full);
    // A snapshot with no runs at all counts as unresolved too.
    let db = toy_world();
    Snap::new(GAME, &[]).runs(vec![]).store(db.as_ref());
    assert_eq!(ctx(&db, None).unwrap().mode, GroundingMode::Full);
}

#[test]
fn one_resolved_run_among_unresolved_ones_is_enough() {
    let db = world(&[("FUN_00005000", 0x5000)]);
    Snap::new(GAME, &[])
        .runs(vec![unresolved_run("r1"), resolved_run("r2")])
        .store(db.as_ref());
    assert_eq!(ctx(&db, None).unwrap().mode, GroundingMode::Observed);
}

#[test]
fn another_corporas_snapshot_does_not_enable_observed() {
    let db = toy_world();
    Snap::new(REF, &[]).store(db.as_ref());
    assert_eq!(ctx(&db, None).unwrap().mode, GroundingMode::Full);
}

#[test]
fn asking_for_observed_without_a_usable_snapshot_is_an_error() {
    let db = toy_world();
    let err = ctx(&db, Some(GroundingMode::Observed))
        .err()
        .expect("no snapshot");
    let text = err.to_string();
    assert!(
        text.contains("observed") && text.contains("calli kb build"),
        "{text}"
    );

    Snap::new(GAME, &[])
        .runs(vec![unresolved_run("r1")])
        .store(db.as_ref());
    assert!(ctx(&db, Some(GroundingMode::Observed)).is_err());

    Snap::new(GAME, &[]).store(db.as_ref()); // newest snapshot is usable
    assert_eq!(
        ctx(&db, Some(GroundingMode::Observed)).unwrap().mode,
        GroundingMode::Observed
    );
}

#[test]
fn explicit_modes_other_than_observed_ignore_the_snapshot() {
    let db = toy_with_snapshot();
    for mode in [
        GroundingMode::None,
        GroundingMode::Facts,
        GroundingMode::Full,
    ] {
        assert_eq!(ctx(&db, Some(mode)).unwrap().mode, mode);
    }
}

// ── none, facts and full are what they were before ───────────────────────────

/// The literal outputs of the older modes for the `toy16` function, as they were
/// before the observed mode existed (the fixture's own facts, no snapshot).
#[test]
fn none_facts_and_full_blocks_and_hashes_are_the_documented_ones() {
    let db = toy_world();
    let e = function_entity(&db);
    let expected_block = format!("{CORE_HEADER}\n{FUNC_FACT_LINES}");
    let annotated = FUNC_SOURCE.replace("*(short *)(unaff_A2 + 0x10)", "unaff_A2->x");

    let none = ctx(&db, Some(GroundingMode::None))
        .unwrap()
        .build_for(&e, FUNC_SOURCE)
        .unwrap();
    assert_eq!(
        (none.block.as_str(), none.annotated_content.as_deref()),
        ("", None)
    );
    assert_eq!(none.artifact_hash(), "");
    assert_eq!(none.hash, expected_hash("", None, "none", FUNC_SOURCE));

    let facts = ctx(&db, Some(GroundingMode::Facts))
        .unwrap()
        .build_for(&e, FUNC_SOURCE)
        .unwrap();
    assert_eq!(facts.block, expected_block);
    assert_eq!(facts.annotated_content, None);
    assert_eq!(
        facts.hash,
        expected_hash(&expected_block, None, "facts", FUNC_SOURCE)
    );

    let full = ctx(&db, Some(GroundingMode::Full))
        .unwrap()
        .build_for(&e, FUNC_SOURCE)
        .unwrap();
    assert_eq!(full.block, expected_block);
    assert_eq!(full.annotated_content.as_deref(), Some(annotated.as_str()));
    assert_eq!(
        full.hash,
        expected_hash(&expected_block, Some(&annotated), "full", FUNC_SOURCE)
    );
}

/// Hashes taken from the behaviour before the observed mode existed (the hash
/// formula is unchanged since then). They pin the hash itself, not only the
/// formula the test above restates. `full` depends on the test adapter's
/// annotation of the source, which is part of what is hashed.
#[test]
fn the_older_modes_hashes_are_pinned_to_their_pre_observed_values() {
    let db = toy_world();
    let e = function_entity(&db);
    let hash = |mode| {
        ctx(&db, Some(mode))
            .unwrap()
            .build_for(&e, FUNC_SOURCE)
            .unwrap()
            .hash
    };
    assert_eq!(hash(GroundingMode::None), PINNED_NONE);
    assert_eq!(hash(GroundingMode::Facts), PINNED_FACTS);
    assert_eq!(hash(GroundingMode::Full), PINNED_FULL);
}

const PINNED_NONE: &str = "140bedbf9c3f6d56a9846d2ba7088798683f4da0c248231336e6a05679e4fdfe";
const PINNED_FACTS: &str = "f3adb44c7122515087a55d654ff0e35e203bbe27a46c58ef210b326ec230555d";
const PINNED_FULL: &str = "a15d3949eb3db2cb9e92da024119baf00bd3f91ecf0d3688f58fae43ae40c28e";

#[test]
fn a_snapshot_changes_nothing_in_the_older_modes() {
    let plain = toy_world();
    let with_snapshot = toy_with_snapshot();
    let e = function_entity(&plain);

    for mode in [
        GroundingMode::None,
        GroundingMode::Facts,
        GroundingMode::Full,
    ] {
        let a = ctx(&plain, Some(mode))
            .unwrap()
            .build_for(&e, FUNC_SOURCE)
            .unwrap();
        let b = ctx(&with_snapshot, Some(mode))
            .unwrap()
            .build_for(&e, FUNC_SOURCE)
            .unwrap();
        assert_eq!(a, b, "mode {}", mode.name());
    }
}

#[test]
fn the_older_modes_never_show_observation_lines_even_for_a_known_routine() {
    let db = toy_with_snapshot();
    let e = function_entity(&db);
    for mode in [GroundingMode::Facts, GroundingMode::Full] {
        let g = ctx(&db, Some(mode))
            .unwrap()
            .build_for(&e, FUNC_SOURCE)
            .unwrap();
        assert!(
            !g.block.contains("Observed in recorded runs"),
            "{}",
            g.block
        );
    }
}

#[test]
fn a_corpus_without_a_snapshot_still_defaults_to_full_with_facts_and_none_without() {
    let facts = toy_world();
    assert_eq!(ctx(&facts, None).unwrap().mode, GroundingMode::Full);
    let none = bare_game();
    assert_eq!(ctx(&none, None).unwrap().mode, GroundingMode::None);
}
