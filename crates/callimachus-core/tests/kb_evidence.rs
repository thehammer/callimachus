//! Evidence runs (format 1), the condition grammar and the knowledge-base
//! config: what loads, what is refused and why. Fictional platform `toy16`.

#[path = "common/kb_runs.rs"]
mod kb_runs;

use callimachus_core::kb::Condition;
use callimachus_core::kb::config::KbConfig;
use callimachus_core::kb::evidence::load_run;
use kb_runs::*;
use serde_json::{Value, json};

const CART: &str = "aa11bb22cc33";

fn good_run(dir: &std::path::Path) -> std::path::PathBuf {
    RunSpec::new("r1", CART)
        .watching("flow", Some(0xff0010), true)
        .state(0, json!({"flow": 2}))
        .state(1, json!({"flow": 4}))
        .executes_in(0, &[0x1000, 0x1004], 10)
        .executes_in(1, &[0x2000], 40)
        .edge(0x1004, 0x2000, 41)
        .write(dir)
}

// ── Loading ──────────────────────────────────────────────────────────────────

#[test]
fn a_valid_run_resolves_with_its_rows_states_and_edges() {
    let d = tempfile::tempdir().unwrap();
    let dir = good_run(d.path());
    let run = load_run(&dir, Some(CART)).expect("valid run resolves");

    assert_eq!(run.id, "r1");
    assert_eq!(run.frames, 600);
    assert_eq!(run.code_range, (0, 0x3f_ffff));
    assert_eq!(run.coverage.len(), 3);
    assert!(
        run.coverage
            .iter()
            .any(|c| c.pc == 0x2000 && c.state == 1 && c.first == 40)
    );
    assert_eq!(run.edges.len(), 1);
    assert_eq!((run.edges[0].from, run.edges[0].to), (0x1004, 0x2000));
    assert_eq!(run.watch.len(), 1);
    assert_eq!(run.watch[0].address, Some(0xff0010));
    assert!(run.watch[0].state);
    assert_eq!(run.states.len(), 2);
}

#[test]
fn a_cartridge_hash_in_a_different_case_still_matches() {
    let d = tempfile::tempdir().unwrap();
    let dir = good_run(d.path());
    assert!(load_run(&dir, Some(&CART.to_uppercase())).is_ok());
}

// ── Failure reasons ──────────────────────────────────────────────────────────

#[test]
fn a_missing_data_file_is_reported_as_missing() {
    let d = tempfile::tempdir().unwrap();
    let dir = good_run(d.path());
    std::fs::remove_file(dir.join("edges.jsonl")).unwrap();
    let err = load_run(&dir, Some(CART)).unwrap_err();
    assert!(err.starts_with("missing"), "{err}");
    assert!(err.contains("edges.jsonl"), "{err}");
}

#[test]
fn a_missing_run_folder_or_manifest_is_reported_as_missing() {
    let d = tempfile::tempdir().unwrap();
    let err = load_run(&d.path().join("nowhere"), Some(CART)).unwrap_err();
    assert!(err.starts_with("missing"), "{err}");

    let dir = good_run(d.path());
    std::fs::remove_file(dir.join("run.json")).unwrap();
    let err = load_run(&dir, Some(CART)).unwrap_err();
    assert!(err.starts_with("missing"), "{err}");
}

#[test]
fn a_changed_byte_is_a_hash_mismatch_naming_the_file() {
    let d = tempfile::tempdir().unwrap();
    let dir = good_run(d.path());
    let path = dir.join("coverage.jsonl");
    let mut bytes = std::fs::read(&path).unwrap();
    // Same length, one digit different.
    let at = bytes.iter().position(|b| *b == b'4').unwrap();
    bytes[at] = b'5';
    std::fs::write(&path, bytes).unwrap();

    let err = load_run(&dir, Some(CART)).unwrap_err();
    assert_eq!(err, "hash mismatch: coverage.jsonl");
}

#[test]
fn an_appended_line_is_a_hash_mismatch() {
    let d = tempfile::tempdir().unwrap();
    let dir = good_run(d.path());
    let path = dir.join("timeline.jsonl");
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str("{\"first\":0,\"last\":1,\"state\":0,\"values\":{}}\n");
    std::fs::write(&path, text).unwrap();
    let err = load_run(&dir, Some(CART)).unwrap_err();
    assert_eq!(err, "hash mismatch: timeline.jsonl");
}

#[test]
fn extra_listed_files_are_verified_too() {
    let d = tempfile::tempdir().unwrap();
    let mut spec = RunSpec::new("r1", CART);
    spec.extra_files
        .insert("notes.bin".into(), "capture notes".into());
    let dir = spec.write(d.path());
    assert!(load_run(&dir, Some(CART)).is_ok());

    std::fs::write(dir.join("notes.bin"), "tampered notes").unwrap();
    let err = load_run(&dir, Some(CART)).unwrap_err();
    assert_eq!(err, "hash mismatch: notes.bin");

    std::fs::remove_file(dir.join("notes.bin")).unwrap();
    let err = load_run(&dir, Some(CART)).unwrap_err();
    assert!(err.starts_with("missing"), "{err}");
}

#[test]
fn a_run_for_another_cartridge_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let dir = good_run(d.path());
    let err = load_run(&dir, Some("ffffffffffff")).unwrap_err();
    assert_eq!(err, "cartridge differs");
}

#[test]
fn a_malformed_line_names_the_file_and_line() {
    let d = tempfile::tempdir().unwrap();
    let good = format!(
        "{}\n",
        json!({"pc": "0x001000", "state": 0, "frames": 1, "first": 1, "last": 1})
    );
    let dir = RunSpec::new("r1", CART)
        .raw_file("coverage.jsonl", &format!("{good}this is not json\n"))
        .write(d.path());
    let err = load_run(&dir, Some(CART)).unwrap_err();
    assert_eq!(err, "malformed: coverage.jsonl:2");
}

#[test]
fn a_row_with_a_bad_address_is_malformed_at_its_line() {
    let d = tempfile::tempdir().unwrap();
    let bad = format!(
        "{}\n",
        json!({"pc": "not-an-address", "state": 0, "frames": 1, "first": 1, "last": 1})
    );
    let dir = RunSpec::new("r1", CART)
        .raw_file("coverage.jsonl", &bad)
        .write(d.path());
    let err = load_run(&dir, Some(CART)).unwrap_err();
    assert_eq!(err, "malformed: coverage.jsonl:1");
}

#[test]
fn an_unknown_format_is_refused_with_its_number() {
    let d = tempfile::tempdir().unwrap();
    let dir = good_run(d.path());
    edit_run_json(&dir, |v| v["format"] = json!(2));
    let err = load_run(&dir, Some(CART)).unwrap_err();
    assert_eq!(err, "unsupported format 2");
}

#[test]
fn a_folder_of_another_kind_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let dir = good_run(d.path());
    edit_run_json(&dir, |v| v["kind"] = json!("something-else"));
    let err = load_run(&dir, Some(CART)).unwrap_err();
    assert!(err.starts_with("unsupported kind"), "{err}");
}

// ── Condition grammar ────────────────────────────────────────────────────────

fn eval(cond: Value, values: &[(&str, i64)]) -> Option<bool> {
    let c = Condition::parse(&cond).unwrap_or_else(|e| panic!("{cond}: {e}"));
    c.eval(&|v| values.iter().find(|(k, _)| *k == v).map(|(_, x)| *x))
}

#[test]
fn comparison_operators_evaluate_over_integers() {
    let v = [("var.flow", 4)];
    assert_eq!(eval(json!({"var": "var.flow", "eq": 4}), &v), Some(true));
    assert_eq!(eval(json!({"var": "var.flow", "eq": 5}), &v), Some(false));
    assert_eq!(eval(json!({"var": "var.flow", "ne": 5}), &v), Some(true));
    assert_eq!(eval(json!({"var": "var.flow", "lt": 5}), &v), Some(true));
    assert_eq!(eval(json!({"var": "var.flow", "lt": 4}), &v), Some(false));
    assert_eq!(eval(json!({"var": "var.flow", "le": 4}), &v), Some(true));
    assert_eq!(eval(json!({"var": "var.flow", "gt": 4}), &v), Some(false));
    assert_eq!(eval(json!({"var": "var.flow", "ge": 4}), &v), Some(true));
}

#[test]
fn integers_may_be_written_as_hex_strings() {
    let v = [("var.flow", 16)];
    assert_eq!(
        eval(json!({"var": "var.flow", "eq": "0x10"}), &v),
        Some(true)
    );
}

#[test]
fn in_and_bit_tests_evaluate() {
    let v = [("var.mode", 0b0110)];
    assert_eq!(
        eval(json!({"var": "var.mode", "in": [1, 6, 9]}), &v),
        Some(true)
    );
    assert_eq!(
        eval(json!({"var": "var.mode", "in": [1, 9]}), &v),
        Some(false)
    );
    assert_eq!(
        eval(json!({"var": "var.mode", "bits_set": 0b0110}), &v),
        Some(true)
    );
    assert_eq!(
        eval(json!({"var": "var.mode", "bits_set": 0b0111}), &v),
        Some(false)
    );
    assert_eq!(
        eval(json!({"var": "var.mode", "bits_clear": 0b1001}), &v),
        Some(true)
    );
    assert_eq!(
        eval(json!({"var": "var.mode", "bits_clear": 0b0010}), &v),
        Some(false)
    );
}

#[test]
fn a_held_button_is_a_bit_of_the_input_mask() {
    // Buttons: up down left right a b c start (bit 0 first).
    let held_b = [("input", 0b10_0000)];
    assert_eq!(
        eval(json!({"var": "input", "held": "b"}), &held_b),
        Some(true)
    );
    assert_eq!(
        eval(json!({"var": "input", "held": "a"}), &held_b),
        Some(false)
    );
    assert_eq!(
        eval(json!({"var": "input", "held": "up"}), &[("input", 1)]),
        Some(true)
    );
    assert_eq!(
        eval(json!({"var": "input", "held": "start"}), &[("input", 0x80)]),
        Some(true)
    );
}

#[test]
fn composites_combine_leaves() {
    let v = [("var.flow", 4), ("var.dead", 0)];
    let c = json!({"all": [
        {"var": "var.flow", "eq": 4},
        {"not": {"var": "var.dead", "in": [1, 2]}},
    ]});
    assert_eq!(eval(c, &v), Some(true));
    let c = json!({"any": [
        {"var": "var.flow", "eq": 9},
        {"var": "var.dead", "eq": 1},
    ]});
    assert_eq!(eval(c, &v), Some(false));
    let c = json!({"any": [
        {"var": "var.flow", "eq": 9},
        {"var": "var.dead", "eq": 0},
    ]});
    assert_eq!(eval(c, &v), Some(true));
}

#[test]
fn a_condition_over_a_value_that_is_not_there_has_no_answer() {
    assert_eq!(eval(json!({"var": "var.flow", "eq": 4}), &[]), None);
}

#[test]
fn a_condition_lists_the_variables_it_reads() {
    let c = Condition::parse(&json!({"all": [
        {"var": "var.b", "eq": 1},
        {"any": [{"var": "var.a", "eq": 1}, {"var": "input", "held": "a"}]},
    ]}))
    .unwrap();
    let vars: Vec<String> = c.variables().into_iter().collect();
    assert_eq!(vars, vec!["input", "var.a", "var.b"]);
}

#[test]
fn condition_errors_name_the_json_path_and_a_reason() {
    let e = Condition::parse(&json!({"any": [
        {"var": "x", "eq": 1},
        {"var": "x", "zz": 1},
    ]}))
    .unwrap_err();
    assert_eq!(e.path, "$.any[1].zz");
    assert!(e.reason.contains("zz"), "{}", e.reason);
}

#[test]
fn malformed_conditions_are_refused() {
    for bad in [
        json!({"all": []}),
        json!({"var": "x"}),
        json!({"var": "x", "eq": 1, "ne": 2}),
        json!({"var": "x", "eq": "not a number"}),
        json!({"var": "x", "in": 4}),
        json!({"var": "x", "held": "b"}), // `held` is only for `input`
        json!({"var": "input", "held": "zz"}), // no such button
        json!(7),
    ] {
        assert!(Condition::parse(&bad).is_err(), "should refuse {bad}");
    }
}

// ── Config validation ────────────────────────────────────────────────────────

fn parse_config(
    v: Value,
    variables: &[&str],
) -> Result<KbConfig, callimachus_core::kb::config::ConfigError> {
    KbConfig::parse(v.to_string().as_bytes(), "kb.json", &|id| {
        variables.contains(&id)
    })
}

#[test]
fn a_valid_config_carries_topics_states_and_the_default_program_space() {
    let c = parse_config(
        json!({
            "format": 1,
            "player_facing_topics": ["weapons"],
            "states": [{"name": "play", "when": {"var": "var.flow", "eq": 4}}],
            "future_key": true,
        }),
        &["var.flow"],
    )
    .expect("valid config");
    assert_eq!(c.player_facing_topics, vec!["weapons"]);
    assert_eq!(c.states.len(), 1);
    assert_eq!(c.states[0].name, "play");
    assert_eq!(c.program_spaces, vec!["rom"]);
}

#[test]
fn program_spaces_can_be_configured() {
    let c = parse_config(
        json!({"format": 1, "program_spaces": ["rom", "banked"]}),
        &[],
    )
    .unwrap();
    assert_eq!(c.program_spaces, vec!["rom", "banked"]);
}

#[test]
fn a_state_naming_an_unknown_variable_fact_is_an_error_with_file_path_and_reason() {
    let e = parse_config(
        json!({"format": 1, "states": [
            {"name": "play", "when": {"var": "var.nope", "eq": 4}}
        ]}),
        &["var.flow"],
    )
    .unwrap_err();
    assert_eq!(e.file, "kb.json");
    assert_eq!(e.path, "$.states[0].when.var");
    assert!(e.reason.contains("var.nope"), "{}", e.reason);
    let shown = e.to_string();
    assert!(
        shown.contains("kb.json") && shown.contains("$.states[0].when.var"),
        "{shown}"
    );
}

#[test]
fn the_input_pseudo_variable_needs_no_fact() {
    let c = parse_config(
        json!({"format": 1, "states": [
            {"name": "holding-b", "when": {"var": "input", "held": "b"}}
        ]}),
        &[],
    );
    assert!(c.is_ok(), "{:?}", c.err());
}

#[test]
fn a_nested_unknown_variable_is_located_by_its_path() {
    let e = parse_config(
        json!({"format": 1, "states": [
            {"name": "a", "when": {"var": "var.flow", "eq": 1}},
            {"name": "b", "when": {"all": [
                {"var": "var.flow", "eq": 1},
                {"var": "var.ghost", "eq": 1}
            ]}},
        ]}),
        &["var.flow"],
    )
    .unwrap_err();
    assert_eq!(e.path, "$.states[1].when.all[1].var");
}

#[test]
fn state_names_must_be_unique_and_not_the_reserved_any() {
    let dup = parse_config(
        json!({"format": 1, "states": [
            {"name": "play", "when": {"var": "input", "held": "a"}},
            {"name": "play", "when": {"var": "input", "held": "b"}},
        ]}),
        &[],
    );
    assert!(dup.is_err());

    let reserved = parse_config(
        json!({"format": 1, "states": [
            {"name": "any", "when": {"var": "input", "held": "a"}},
        ]}),
        &[],
    );
    assert!(reserved.is_err());
}

#[test]
fn a_config_of_another_format_or_not_json_is_refused() {
    assert!(parse_config(json!({"format": 2}), &[]).is_err());
    assert!(parse_config(json!({"states": []}), &[]).is_err());
    let e = KbConfig::parse(b"{ nope", "kb.json", &|_| false).unwrap_err();
    assert_eq!(e.file, "kb.json");
}

// ── Review-fix pins ──────────────────────────────────────────────────────────

#[test]
fn a_truncation_without_a_frame_still_loads() {
    let d = tempfile::tempdir().unwrap();

    let dir = good_run(d.path());
    edit_run_json(&dir, |v| v["truncated"] = json!({"reason": "row cap"}));
    let run = load_run(&dir, Some(CART)).expect("no frame is fine");
    let t = run.truncated.expect("still truncated");
    assert_eq!((t.frame, t.reason.as_str()), (None, "row cap"));

    edit_run_json(&dir, |v| {
        v["truncated"] = json!({"frame": null, "reason": "row cap"})
    });
    let run = load_run(&dir, Some(CART)).expect("null frame is fine");
    assert_eq!(run.truncated.unwrap().frame, None);

    edit_run_json(&dir, |v| {
        v["truncated"] = json!({"frame": 300, "reason": "budget"})
    });
    let run = load_run(&dir, Some(CART)).unwrap();
    assert_eq!(run.truncated.unwrap().frame, Some(300));
}

#[test]
fn a_corpus_without_a_program_hash_says_so_instead_of_blaming_the_cartridge() {
    let d = tempfile::tempdir().unwrap();
    let dir = good_run(d.path());
    let err = load_run(&dir, None).unwrap_err();
    assert!(err.contains("corpus has no program hash"), "{err}");
    assert!(!err.contains("cartridge differs"), "{err}");

    let err = load_run(&dir, Some("0123abcd")).unwrap_err();
    assert!(err.contains("cartridge differs"), "{err}");
}

// ── Cost of loading many large runs ──────────────────────────────────────────

/// Rows per run: sized for debug builds, where hashing and parsing are slow.
const ROWS: u64 = 6_000;

/// A run with `rows` coverage rows (distinct pcs, so each run differs by `seed`).
fn big_run(id: &str, rows: u64, seed: u64) -> RunSpec {
    let mut spec = RunSpec::new(id, CART);
    for i in 0..rows {
        spec.coverage
            .push((0x1000 + i * 2, 0, 3 + seed, 10 + i, 12 + i));
    }
    spec
}

#[test]
fn reloading_unchanged_large_runs_is_cheap_and_a_changed_file_is_still_caught() {
    use std::time::Instant;

    let d = tempfile::tempdir().unwrap();
    let dirs: Vec<_> = (0..6)
        .map(|i| big_run(&format!("big{i}"), ROWS, i).write(d.path()))
        .collect();

    let timed = |dirs: &[std::path::PathBuf]| {
        let t = Instant::now();
        for dir in dirs {
            let run = load_run(dir, Some(CART)).expect("loads");
            assert_eq!(run.coverage.len() as u64, ROWS);
        }
        t.elapsed()
    };
    let cold = timed(&dirs);
    let warm = timed(&dirs);
    eprintln!("cold {cold:?}, warm {warm:?}");
    assert!(cold.as_secs() < 60, "cold pass took {cold:?}");
    assert!(
        warm < cold,
        "the second pass over unchanged runs is faster: cold {cold:?}, warm {warm:?}"
    );

    // A data file that changed after the first load is caught, whatever was
    // cached: same path, same length, different bytes.
    let victim = &dirs[0];
    let path = victim.join("coverage.jsonl");
    let mut bytes = std::fs::read(&path).unwrap();
    let at = bytes.iter().position(|&b| b == b'3').unwrap();
    bytes[at] = b'4';
    std::fs::write(&path, bytes).unwrap();
    let err = load_run(victim, Some(CART)).unwrap_err();
    assert!(err.starts_with("hash mismatch"), "{err}");
    assert!(err.contains("coverage.jsonl"), "{err}");
}

#[test]
fn what_a_run_loads_follows_its_files_not_its_path() {
    let d = tempfile::tempdir().unwrap();
    let first = RunSpec::new("same", CART)
        .executes(&[0x1000], 10)
        .write(d.path());
    assert_eq!(load_run(&first, Some(CART)).unwrap().coverage.len(), 1);

    // The folder is rewritten with different, validly hashed content: the
    // new content must load, not the old.
    let again = RunSpec::new("same", CART)
        .executes(&[0x1000, 0x1004, 0x1008], 10)
        .write(d.path());
    assert_eq!(again, first);
    assert_eq!(load_run(&again, Some(CART)).unwrap().coverage.len(), 3);

    // The same content at another path loads identically.
    let other = tempfile::tempdir().unwrap();
    let copy = RunSpec::new("same", CART)
        .executes(&[0x1000, 0x1004, 0x1008], 10)
        .write(other.path());
    assert_eq!(load_run(&copy, Some(CART)).unwrap().coverage.len(), 3);
}
