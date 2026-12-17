//! The `toy16` world for the fact-propagation tests: four decompiled-style
//! functions, each with a stored source chunk, wired so that every kind of fact
//! change reaches a different, known set of them.
//!
//! * `FUN_00001000` writes the variable `RAM_ff0010` (alias `0xff0010`); no
//!   other function touches it. At the start no fact describes it, so its
//!   grounding is empty.
//! * `FUN_00002000` reads `DAT_00ff0020` and writes the layout field
//!   `obj.y` (`unaff_A2+0x20`).
//! * `FUN_00003000` reads the version port `DAT_00a10001`, linked to the
//!   reference corpus.
//! * `FUN_00004000` (the grounding fixture's function) calls `FUN_00001000`,
//!   writes the layout field `obj.x` (`unaff_A2+0x10`) and reads
//!   `DAT_00a10001`.
//!
//! Baseline facts: the reference corpus's version port and region variant, a
//! `constant` for `0x2c0`, and the `obj` layout (fields `x` and `y`, scoped to
//! `FUN_00004000` and `FUN_00002000`). There is deliberately no fact for
//! `RAM_ff0010` and no routine fact for `FUN_00001000`: tests add those.
//!
//! Include after the grounding fixture, as a sibling module named `fixture`:
//! `#[path = ".../grounding_fixture.rs"] mod fixture;`
//! `#[path = ".../propagation_world.rs"] mod world;`
#![allow(dead_code)]

use std::sync::Arc;

use callimachus_core::Collection;
use callimachus_core::corrections::fact_import::import;
use callimachus_core::corrections::link_addresses::link_addresses;
use callimachus_core::storage::{SqliteBackend, StorageBackend};
use callimachus_core::types::{CollectionKind, MemberType};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::fixture::*;

pub const F1: &str = "FUN_00001000";
pub const F2: &str = "FUN_00002000";
pub const F3: &str = "FUN_00003000";
pub const F4: &str = FUNC;
pub const ALL_FUNCTIONS: [&str; 4] = [F1, F2, F3, F4];

pub fn function_id(name: &str) -> String {
    format!("{GAME}:{}", name.to_lowercase())
}

const SRC_1: &str = "void FUN_00001000(void)\n{\n  RAM_ff0010 = 1;\n}\n";
const SRC_2: &str = "void FUN_00002000(void)\n{\n  short sVar1;\n\n  sVar1 = DAT_00ff0020;\n  *(short *)(unaff_A2 + 0x20) = sVar1;\n}\n";
const SRC_3: &str = "void FUN_00003000(void)\n{\n  short sVar1;\n\n  sVar1 = _DAT_00a10001;\n}\n";

// ── facts ────────────────────────────────────────────────────────────────────

/// The `obj` layout: field `x` at 0x10 (written by `FUN_00004000`) and a field
/// at 0x20 named `y_name` (written by `FUN_00002000`).
pub fn layout_with_y(y_name: &str) -> Value {
    json!({
        "id": "layout.obj", "kind": "layout", "topic": "other",
        "summary": "Active object record",
        "data": {
            "name": "obj",
            "bases": ["unaff_A2"],
            "functions": [F4, F2],
            "fields": [
                {"offset": "0x10", "name": "x", "type": "s16",
                 "summary": "x position, whole pixels", "confidence": "confirmed"},
                {"offset": "0x20", "name": y_name, "type": "s16",
                 "summary": "y position, whole pixels", "confidence": "confirmed"}
            ]
        },
        "confidence": "inferred", "evidence": ["ev.obj"]
    })
}

/// The game-corpus facts the world starts with.
pub fn baseline_game_facts() -> Vec<Value> {
    vec![constant_fact(), layout_with_y("y")]
}

/// A variable fact for `RAM_ff0010` (mirror spelling, masked to 0xff0010).
pub fn counter_fact(summary: &str) -> Value {
    var_fact("var.counter", summary, "confirmed", "0xFFFF0010", "wram")
}

/// Import `facts` into the game corpus and retract every other fact there.
pub fn import_pruning(db: &Arc<SqliteBackend>, facts: Vec<Value>) {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("facts.json");
    std::fs::write(&p, json!({"format": 1, "facts": facts}).to_string()).unwrap();
    let report = import(db.as_ref(), GAME, &[p], true).unwrap();
    assert!(report.rejected.is_empty(), "{:?}", report.rejected);
}

// ── the world ────────────────────────────────────────────────────────────────

pub fn propagation_world() -> Arc<SqliteBackend> {
    let db = bare_game();
    add_corpus(db.as_ref(), REF, corpus_config(Some("reference")));
    db.collection_insert(&Collection::new(COLL, COLL, CollectionKind::Domain))
        .unwrap();
    db.collection_add_member(COLL, GAME, MemberType::Corpus)
        .unwrap();
    db.collection_add_member(COLL, REF, MemberType::Corpus)
        .unwrap();

    add_function_with_source(db.as_ref(), F1, Some(0x1000), SRC_1);
    add_function_with_source(db.as_ref(), F2, Some(0x2000), SRC_2);
    add_function_with_source(db.as_ref(), F3, Some(0x3000), SRC_3);
    add_function_with_source(db.as_ref(), F4, Some(0x4000), FUNC_SOURCE);

    add_entity(db.as_ref(), GAME, "RAM_ff0010", "variable", Some(0xff0010));
    add_entity(
        db.as_ref(),
        GAME,
        "DAT_00ff0020",
        "variable",
        Some(0xff0020),
    );
    add_entity(
        db.as_ref(),
        GAME,
        "DAT_00a10001",
        "variable",
        Some(0xa10001),
    );
    // Register-style bases are function-qualified: `{name}@{function}`.
    add_entity_with_id(
        db.as_ref(),
        GAME,
        "game:unaff_a2+0x10@fun_00004000",
        "unaff_A2+0x10",
        "field",
        None,
    );
    add_entity_with_id(
        db.as_ref(),
        GAME,
        "game:unaff_a2+0x20@fun_00002000",
        "unaff_A2+0x20",
        "field",
        None,
    );

    add_edge(
        db.as_ref(),
        "w1",
        &function_id(F1),
        "game:ram_ff0010",
        "writes",
    );
    add_edge(
        db.as_ref(),
        "w2",
        &function_id(F2),
        "game:dat_00ff0020",
        "reads",
    );
    add_edge(
        db.as_ref(),
        "w3",
        &function_id(F2),
        "game:unaff_a2+0x20@fun_00002000",
        "writes",
    );
    add_edge(
        db.as_ref(),
        "w4",
        &function_id(F3),
        "game:dat_00a10001",
        "reads",
    );
    add_edge(
        db.as_ref(),
        "w5",
        &function_id(F4),
        "game:unaff_a2+0x10@fun_00004000",
        "writes",
    );
    add_edge(
        db.as_ref(),
        "w6",
        &function_id(F4),
        "game:dat_00a10001",
        "reads",
    );
    add_edge(
        db.as_ref(),
        "w7",
        &function_id(F4),
        &function_id(F1),
        "calls",
    );

    import_facts(
        &db,
        REF,
        vec![
            var_fact("io.version", "Version port", "confirmed", "0xA10001", "io"),
            fact(
                "variant.region-bits",
                "variant",
                "region bits 7-6 select 50/60 Hz and language",
                "confirmed",
                json!({"variant": "region", "affects": ["io.version"]}),
            ),
        ],
    );
    import_facts(&db, GAME, baseline_game_facts());
    assert_eq!(link_addresses(db.as_ref(), COLL).unwrap(), 1);
    db
}
