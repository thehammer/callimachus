//! Tests for `calli kb ...`: run registration, build, report, show and seeds.
//! Fictional platform `toy16`; the corpus is a binary-export corpus whose
//! source is a small synthetic bundle in a temp dir. No LLM is involved.

#[path = "../../../callimachus-core/tests/common/kb_runs.rs"]
pub(super) mod kb_runs;

use std::path::{Path, PathBuf};

use callimachus_adapter_binexport::merge_platform_config;
use callimachus_core::kb::report::ExpandOptions;
use callimachus_core::storage::{SqliteBackend, StorageBackend};
use callimachus_core::types::Corpus;
use kb_runs::RunSpec;
use serde_json::{Value, json};

use crate::commands::kb::{
    build_cmd, report_cmd, runs_add, runs_list, runs_remove, seeds_cmd, show_cmd,
};

const CORP: &str = "toy";
const CART: &str = "def456";

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

/// A bundle with one routine of three blocks (0x1000, 0x100a, 0x1014).
fn write_bundle(root: &Path) {
    write(
        root,
        "manifest.json",
        &json!({
            "format": 1, "kind": "binary-export",
            "platform": {"id": "toy16", "profile_sha256": "abc123", "cpu": "toycpu", "address_bits": 24},
            "cartridge": {"sha256": CART, "size": 8192},
            "tools": {"decompiler": "d", "exporter": "e"}, "rounds": 1,
            "counts": {"functions": 1, "decompile_failed": 0}
        })
        .to_string(),
    );
    write(
        root,
        "functions.jsonl",
        &format!(
            "{}\n",
            json!({"address":"0x001000","name":"weapon","size":32,"c":null,"asm":null,
                   "decompile_ok":true,"discovered_by":["analysis"],"ranges":[["0x001000","0x00101f"]]})
        ),
    );
    let blocks = [
        ("0x001000", "0x001008", "0x001009"),
        ("0x00100a", "0x001012", "0x001013"),
        ("0x001014", "0x00101c", "0x00101f"),
    ];
    write(
        root,
        "blocks.jsonl",
        &blocks
            .iter()
            .map(|(s, l, e)| {
                format!(
                    "{}\n",
                    json!({"function":"0x001000","start":s,"last":l,"end":e,"instructions":3,"succ":[],"indirect":false})
                )
            })
            .collect::<String>(),
    );
}

struct Fixture {
    _bundle: tempfile::TempDir,
    scratch: tempfile::TempDir,
    db: SqliteBackend,
}

impl Fixture {
    fn new() -> Self {
        let bundle = tempfile::tempdir().unwrap();
        write_bundle(bundle.path());
        let db = SqliteBackend::open_in_memory().unwrap();
        db.corpus_insert(&Corpus::new(
            CORP.into(),
            "Toy".into(),
            "binary-export".into(),
            bundle.path().to_str().unwrap().into(),
        ))
        .unwrap();
        let mut cfg = json!({});
        merge_platform_config(&mut cfg, bundle.path()).unwrap();
        db.corpus_set_config(CORP, &cfg).unwrap();
        Fixture {
            _bundle: bundle,
            scratch: tempfile::tempdir().unwrap(),
            db,
        }
    }

    fn dir(&self, name: &str) -> PathBuf {
        let d = self.scratch.path().join(name);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn config(&self) -> PathBuf {
        let p = self.scratch.path().join("kb.json");
        std::fs::write(&p, json!({"format": 1}).to_string()).unwrap();
        p
    }

    /// Write a run folder under a unique parent.
    fn run(&self, spec: &RunSpec) -> PathBuf {
        spec.write(&self.dir(&format!("runs-{}", spec.id)))
    }
}

fn reaches_first_two() -> RunSpec {
    RunSpec::new("r1", CART).executes(&[0x1000, 0x100a], 10)
}

fn reaches_last() -> RunSpec {
    RunSpec::new("r2", CART).executes(&[0x1014], 20)
}

fn hidden_code() -> RunSpec {
    RunSpec::new("r3", CART)
        .executes(&[0x1000, 0x1800, 0x1804], 10)
        .edge(0x1004, 0x1800, 12)
}

// ── runs ─────────────────────────────────────────────────────────────────────

#[test]
fn runs_add_registers_each_folder_and_runs_list_shows_them() {
    let f = Fixture::new();
    let (a, b) = (f.run(&reaches_first_two()), f.run(&reaches_last()));
    let out = runs_add(&f.db, CORP, &[a, b]).unwrap();
    assert!(out.contains("r1") && out.contains("r2"), "{out}");

    let list = runs_list(&f.db, CORP).unwrap();
    let ids: Vec<&str> = list
        .lines()
        .map(|l| l.split('\t').next().unwrap())
        .collect();
    assert_eq!(ids, vec!["r1", "r2"], "{list}");
    // Stored by absolute path.
    for line in list.lines() {
        let path = line.split('\t').nth(1).unwrap();
        assert!(Path::new(path).is_absolute(), "{line}");
    }
}

#[test]
fn runs_list_says_so_when_nothing_is_registered() {
    let f = Fixture::new();
    let out = runs_list(&f.db, CORP).unwrap();
    assert!(out.contains("no runs"), "{out}");
}

#[test]
fn registering_the_same_run_twice_is_harmless() {
    let f = Fixture::new();
    let a = f.run(&reaches_first_two());
    runs_add(&f.db, CORP, std::slice::from_ref(&a)).unwrap();
    runs_add(&f.db, CORP, &[a]).unwrap();
    assert_eq!(runs_list(&f.db, CORP).unwrap().lines().count(), 1);
}

#[test]
fn a_run_id_already_registered_from_another_path_is_refused() {
    let f = Fixture::new();
    runs_add(&f.db, CORP, &[f.run(&reaches_first_two())]).unwrap();
    // Same id, different folder.
    let other = reaches_first_two().write(&f.dir("elsewhere"));
    let err = runs_add(&f.db, CORP, &[other]).unwrap_err().to_string();
    assert!(err.contains("r1"), "{err}");
    assert_eq!(runs_list(&f.db, CORP).unwrap().lines().count(), 1);
}

#[test]
fn a_folder_that_is_not_a_run_cannot_be_registered() {
    let f = Fixture::new();
    let err = runs_add(&f.db, CORP, &[f.dir("empty")])
        .unwrap_err()
        .to_string();
    assert!(err.contains("run.json"), "{err}");
    assert!(runs_add(&f.db, CORP, &[f.scratch.path().join("absent")]).is_err());
    assert!(runs_list(&f.db, CORP).unwrap().contains("no runs"));
}

#[test]
fn runs_remove_unregisters_by_id_and_refuses_unknown_ids() {
    let f = Fixture::new();
    runs_add(
        &f.db,
        CORP,
        &[f.run(&reaches_first_two()), f.run(&reaches_last())],
    )
    .unwrap();
    let out = runs_remove(&f.db, CORP, "r1").unwrap();
    assert!(out.contains("r1"), "{out}");
    let list = runs_list(&f.db, CORP).unwrap();
    assert!(!list.contains("r1") && list.contains("r2"), "{list}");
    let err = runs_remove(&f.db, CORP, "r1").unwrap_err().to_string();
    assert!(err.contains("r1"), "{err}");
}

#[test]
fn run_commands_refuse_an_unknown_corpus() {
    let f = Fixture::new();
    assert!(runs_list(&f.db, "nope").is_err());
    assert!(runs_remove(&f.db, "nope", "r1").is_err());
}

// ── run paths and the evidence root ──────────────────────────────────────────

fn set_evidence_root(f: &Fixture, root: Option<&Path>) {
    let mut cfg = f.db.corpus_require(CORP).unwrap().config;
    match root {
        Some(r) => cfg["evidence_root"] = json!(r.to_str().unwrap()),
        None => {
            cfg.as_object_mut().unwrap().remove("evidence_root");
        }
    }
    f.db.corpus_set_config(CORP, &cfg).unwrap();
}

fn stored_path(f: &Fixture, id: &str) -> String {
    runs_list(&f.db, CORP)
        .unwrap()
        .lines()
        .find(|l| l.starts_with(&format!("{id}\t")))
        .unwrap_or_else(|| panic!("{id} not listed"))
        .split('\t')
        .nth(1)
        .unwrap()
        .to_string()
}

#[test]
fn a_run_under_the_evidence_root_is_stored_relative_and_still_loads() {
    let f = Fixture::new();
    set_evidence_root(&f, Some(f.scratch.path()));
    let dir = f.run(&reaches_first_two());
    runs_add(&f.db, CORP, &[dir]).unwrap();

    let stored = stored_path(&f, "r1");
    assert!(Path::new(&stored).is_relative(), "{stored}");
    assert!(stored.ends_with("r1"), "{stored}");

    let out = build_cmd(&f.db, CORP, &f.config()).unwrap();
    assert!(out.contains("routines 1 known (1 reached"), "{out}");
    let report = report_cmd(&f.db, CORP, false, None).unwrap();
    assert!(!report.contains("unresolved runs: r1"), "{report}");
}

#[test]
fn a_run_outside_the_evidence_root_is_stored_absolute() {
    let f = Fixture::new();
    let root = tempfile::tempdir().unwrap();
    set_evidence_root(&f, Some(root.path()));
    let dir = f.run(&reaches_first_two());
    runs_add(&f.db, CORP, &[dir]).unwrap();

    let stored = stored_path(&f, "r1");
    assert!(Path::new(&stored).is_absolute(), "{stored}");
    let out = build_cmd(&f.db, CORP, &f.config()).unwrap();
    assert!(out.contains("routines 1 known (1 reached"), "{out}");
}

#[test]
fn a_relative_run_path_without_an_evidence_root_is_unresolved_with_a_reason() {
    let f = Fixture::new();
    set_evidence_root(&f, Some(f.scratch.path()));
    runs_add(&f.db, CORP, &[f.run(&reaches_first_two())]).unwrap();
    assert!(Path::new(&stored_path(&f, "r1")).is_relative());

    set_evidence_root(&f, None);
    build_cmd(&f.db, CORP, &f.config()).unwrap();
    let report = report_cmd(&f.db, CORP, false, None).unwrap();
    assert!(report.contains("unresolved runs: r1:"), "{report}");
    assert!(report.contains("evidence root"), "{report}");
}

// ── seeds and regions inside routines ────────────────────────────────────────

#[test]
fn seeds_for_hidden_code_inside_a_routine_say_there_is_nothing_to_seed() {
    let f = Fixture::new();
    // Drop the last block: 0x1014-0x101f stays in the routine's range but is
    // in no block, so executing there is hidden code inside the routine.
    write(
        f._bundle.path(),
        "blocks.jsonl",
        &[
            ("0x001000", "0x001008", "0x001009"),
            ("0x00100a", "0x001012", "0x001013"),
        ]
        .iter()
        .map(|(s, l, e)| {
            format!(
                "{}\n",
                json!({"function":"0x001000","start":s,"last":l,"end":e,"instructions":3,"succ":[],"indirect":false})
            )
        })
        .collect::<String>(),
    );
    let spec = RunSpec::new("r5", CART).executes(&[0x1000, 0x1018], 10);
    runs_add(&f.db, CORP, &[f.run(&spec)]).unwrap();
    build_cmd(&f.db, CORP, &f.config()).unwrap();

    let out = f.scratch.path().join("seeds.json");
    let msg = seeds_cmd(&f.db, CORP, &out).unwrap();
    assert!(msg.contains("no hidden code"), "{msg}");
    assert!(!out.exists(), "no file is written");
    let report = report_cmd(&f.db, CORP, false, None).unwrap();
    assert!(report.contains("hidden inside routines 1"), "{report}");
}

// ── build ────────────────────────────────────────────────────────────────────

#[test]
fn build_prints_the_headline_and_a_changed_line() {
    let f = Fixture::new();
    runs_add(&f.db, CORP, &[f.run(&reaches_first_two())]).unwrap();
    let out = build_cmd(&f.db, CORP, &f.config()).unwrap();

    let first = out.lines().next().unwrap();
    assert!(
        first.contains("toy") && first.contains("knowledge base"),
        "{out}"
    );
    assert!(out.contains("routines 1 known (1 reached"), "{out}");
    assert!(out.lines().any(|l| l.starts_with("changed:")), "{out}");
    assert!(out.contains("changed: first build"), "{out}");
}

#[test]
fn a_second_build_reports_what_changed_since_the_first() {
    let f = Fixture::new();
    runs_add(&f.db, CORP, &[f.run(&reaches_first_two())]).unwrap();
    build_cmd(&f.db, CORP, &f.config()).unwrap();

    runs_add(&f.db, CORP, &[f.run(&reaches_last())]).unwrap();
    let out = build_cmd(&f.db, CORP, &f.config()).unwrap();
    assert!(
        out.contains("changed: routines 0, blocks 1, hidden 0"),
        "{out}"
    );
}

#[test]
fn an_identical_rebuild_says_nothing_was_stored() {
    let f = Fixture::new();
    runs_add(&f.db, CORP, &[f.run(&reaches_first_two())]).unwrap();
    build_cmd(&f.db, CORP, &f.config()).unwrap();
    let out = build_cmd(&f.db, CORP, &f.config()).unwrap();
    assert!(out.contains("nothing stored"), "{out}");
    assert!(
        out.contains("changed: routines 0, blocks 0, hidden 0"),
        "{out}"
    );
}

#[test]
fn a_bad_config_is_refused_naming_the_file_path_and_reason() {
    let f = Fixture::new();
    let cfg = f.scratch.path().join("bad-kb.json");
    std::fs::write(
        &cfg,
        json!({"format": 1, "states": [
            {"name": "play", "when": {"var": "var.ghost", "eq": 4}}
        ]})
        .to_string(),
    )
    .unwrap();
    let err = build_cmd(&f.db, CORP, &cfg).unwrap_err().to_string();
    assert!(err.contains("bad-kb.json"), "{err}");
    assert!(err.contains("$.states[0].when.var"), "{err}");
    assert!(err.contains("var.ghost"), "{err}");
}

#[test]
fn a_missing_config_file_is_an_error() {
    let f = Fixture::new();
    assert!(build_cmd(&f.db, CORP, &f.scratch.path().join("nope.json")).is_err());
}

#[test]
fn build_needs_a_binary_export_corpus() {
    let f = Fixture::new();
    f.db.corpus_insert(&Corpus::new(
        "plain".into(),
        "Plain".into(),
        "code".into(),
        "/tmp/dummy".into(),
    ))
    .unwrap();
    let err = build_cmd(&f.db, "plain", &f.config())
        .unwrap_err()
        .to_string();
    assert!(err.contains("binary-export"), "{err}");
}

#[test]
fn a_run_for_another_program_shows_as_unresolved_in_the_build() {
    let f = Fixture::new();
    let foreign = RunSpec::new("r8", "0123abcd").executes(&[0x1000], 5);
    runs_add(&f.db, CORP, &[f.run(&foreign)]).unwrap();
    build_cmd(&f.db, CORP, &f.config()).unwrap();
    let report = report_cmd(&f.db, CORP, false, None).unwrap();
    assert!(
        report.contains("unresolved runs: r8: cartridge differs"),
        "{report}"
    );
}

// ── report and show ──────────────────────────────────────────────────────────

#[test]
fn report_and_show_need_a_build_first() {
    let f = Fixture::new();
    let err = report_cmd(&f.db, CORP, false, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("kb build"), "{err}");
    assert!(show_cmd(&f.db, CORP, "hidden", &ExpandOptions::default(), false).is_err());
}

#[test]
fn report_prints_text_or_json_of_the_latest_build() {
    let f = Fixture::new();
    runs_add(&f.db, CORP, &[f.run(&reaches_first_two())]).unwrap();
    build_cmd(&f.db, CORP, &f.config()).unwrap();

    let text = report_cmd(&f.db, CORP, false, None).unwrap();
    assert!(text.contains("knowledge base"), "{text}");
    assert!(text.contains("routines 1 known"), "{text}");

    let j: Value = serde_json::from_str(&report_cmd(&f.db, CORP, true, None).unwrap()).unwrap();
    assert_eq!(j["routines"]["reached"]["expand"], "routines.reached");
    assert_eq!(j["routines"]["reached"]["count"], 1);
    assert_eq!(j["blocks"]["static_only"]["count"], 1);
}

#[test]
fn show_expands_one_count_as_text_or_json_and_refuses_unknown_keys() {
    let f = Fixture::new();
    runs_add(&f.db, CORP, &[f.run(&reaches_first_two())]).unwrap();
    build_cmd(&f.db, CORP, &f.config()).unwrap();
    let opts = ExpandOptions::default();

    let text = show_cmd(&f.db, CORP, "blocks.static-only", &opts, false).unwrap();
    assert!(text.contains("0x001014"), "{text}");

    let j: Value =
        serde_json::from_str(&show_cmd(&f.db, CORP, "blocks.static-only", &opts, true).unwrap())
            .unwrap();
    assert_eq!(j["total"], 1);
    assert_eq!(j["items"][0]["start"], "0x001014");

    let err = show_cmd(&f.db, CORP, "routines.sideways", &opts, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("routines.sideways"), "{err}");
}

// ── seeds ────────────────────────────────────────────────────────────────────

#[test]
fn seeds_writes_a_code_seeds_file_for_hidden_code() {
    let f = Fixture::new();
    runs_add(&f.db, CORP, &[f.run(&hidden_code())]).unwrap();
    build_cmd(&f.db, CORP, &f.config()).unwrap();

    let out = f.scratch.path().join("seeds.json");
    let msg = seeds_cmd(&f.db, CORP, &out).unwrap();
    assert!(msg.contains("seeds.json"), "{msg}");

    let v: Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(v["format"], 1);
    assert_eq!(v["kind"], "code-seeds");
    let seeds = v["seeds"].as_array().unwrap();
    assert_eq!(seeds.len(), 1, "{v}");
    // Entered from 0x1004, so the seed is the edge's target.
    assert_eq!(seeds[0]["address"], "0x001800");
    assert!(
        seeds[0]["reason"].as_str().unwrap().contains("0x001004"),
        "{v}"
    );
}

#[test]
fn seeds_writes_nothing_when_there_is_no_hidden_code() {
    let f = Fixture::new();
    runs_add(&f.db, CORP, &[f.run(&reaches_first_two())]).unwrap();
    build_cmd(&f.db, CORP, &f.config()).unwrap();

    let out = f.scratch.path().join("seeds.json");
    let msg = seeds_cmd(&f.db, CORP, &out).unwrap();
    assert!(msg.contains("no hidden code"), "{msg}");
    assert!(!out.exists(), "no file is written");
}

#[test]
fn seeds_need_a_build() {
    let f = Fixture::new();
    let out = f.scratch.path().join("seeds.json");
    assert!(seeds_cmd(&f.db, CORP, &out).is_err());
    assert!(!out.exists());
}
