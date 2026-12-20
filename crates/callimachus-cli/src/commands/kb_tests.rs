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
    about_cmd, build_cmd, build_cmd_with, report_cmd, runs_add, runs_list, runs_remove, seeds_cmd,
    show_cmd,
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
    let msg = seeds_cmd(&f.db, CORP, &out, None).unwrap();
    assert!(msg.contains("no hidden code"), "{msg}");
    assert!(!out.exists(), "no file is written");
    let report = report_cmd(&f.db, CORP, false, None).unwrap();
    assert!(report.contains("hidden inside routines 1"), "{report}");
}

// ── about ────────────────────────────────────────────────────────────────────

/// The one-routine bundle plus a one-byte function at 0x2000 that has no block.
fn about_fixture() -> Fixture {
    let f = Fixture::new();
    let p = f._bundle.path().join("functions.jsonl");
    let mut text = std::fs::read_to_string(&p).unwrap();
    text.push_str(&format!(
        "{}\n",
        json!({"address":"0x002000","name":"tiny","size":1,"c":null,"asm":null,
               "decompile_ok":true,"discovered_by":["analysis"]})
    ));
    std::fs::write(&p, text).unwrap();
    runs_add(&f.db, CORP, &[f.run(&reaches_first_two())]).unwrap();
    build_cmd(&f.db, CORP, &f.config()).unwrap();
    f
}

fn about_json(f: &Fixture, addr: &str) -> Value {
    let out = about_cmd(&f.db, CORP, addr, true).unwrap_or_else(|e| panic!("{addr}: {e:#}"));
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"))
}

#[test]
fn about_an_address_inside_a_routine_names_the_routine_and_the_block_holding_it() {
    let f = about_fixture();
    // 0x1004 is inside weapon's first block, not its entry.
    let v = about_json(&f, "0x001004");
    assert_eq!(v["routine"]["name"], "weapon", "{v}");
    assert_eq!(v["routine"]["address"], "0x001000", "{v}");
    assert_eq!(v["block"]["start"], "0x001000", "{v}");
    assert_eq!(v["block"]["end"], "0x001009", "{v}");
    assert_eq!(v["block"]["status"], "reached", "{v}");

    // An address in the last block (never run in r1).
    let v = about_json(&f, "0x00101a");
    assert_eq!(v["routine"]["name"], "weapon", "{v}");
    assert_eq!(v["block"]["start"], "0x001014", "{v}");
    assert_eq!(v["block"]["status"], "static-only", "{v}");

    let text = about_cmd(&f.db, CORP, "0x001004", false).unwrap();
    assert!(
        text.contains("weapon") && text.contains("0x001000"),
        "{text}"
    );
}

#[test]
fn about_an_address_in_no_routine_is_an_error() {
    let f = about_fixture();
    let err = about_cmd(&f.db, CORP, "0x001500", false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("0x001500"), "{err}");
    assert!(about_cmd(&f.db, CORP, "not-an-address", false).is_err());
}

#[test]
fn about_a_routine_without_blocks_of_its_own_reports_the_routine_as_its_one_block() {
    let f = about_fixture();
    let v = about_json(&f, "0x002000");
    assert_eq!(v["routine"]["name"], "tiny", "{v}");
    assert!(v["block"].is_object(), "exactly one block: {v}");
    assert_eq!(v["block"]["start"], "0x002000", "{v}");
    assert_eq!(v["block"]["end"], "0x002000", "{v}");
}

#[test]
fn about_needs_a_build() {
    let f = Fixture::new();
    assert!(about_cmd(&f.db, CORP, "0x001000", false).is_err());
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
        out.contains("changed: routines 0, blocks 1, hidden 0, claims 0"),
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
        out.contains("changed: routines 0, blocks 0, hidden 0, claims 0"),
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

/// Make every file of a run folder look an hour old, so the parse cache
/// trusts it by size and mtime once hashed.
fn age_files(dir: &Path) {
    let t = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    for e in std::fs::read_dir(dir).unwrap() {
        std::fs::OpenOptions::new()
            .write(true)
            .open(e.unwrap().path())
            .unwrap()
            .set_modified(t)
            .unwrap();
    }
}

#[test]
fn build_verify_rehashes_files_that_size_and_mtime_would_vouch_for() {
    let f = Fixture::new();
    let dir = f.run(&reaches_first_two());
    age_files(&dir);
    runs_add(&f.db, CORP, std::slice::from_ref(&dir)).unwrap();
    build_cmd(&f.db, CORP, &f.config()).unwrap();

    // Change the file without changing its length or its mtime.
    let cov = dir.join("coverage.jsonl");
    let mtime = std::fs::metadata(&cov).unwrap().modified().unwrap();
    let text = std::fs::read_to_string(&cov).unwrap();
    std::fs::write(&cov, text.replace("0x00100a", "0x001014")).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&cov)
        .unwrap()
        .set_modified(mtime)
        .unwrap();

    build_cmd_with(&f.db, CORP, &f.config(), false).unwrap();
    let report = report_cmd(&f.db, CORP, false, None).unwrap();
    assert!(
        report.contains("unresolved runs: none"),
        "a normal build trusts size and mtime: {report}"
    );

    build_cmd_with(&f.db, CORP, &f.config(), true).unwrap();
    let report = report_cmd(&f.db, CORP, false, None).unwrap();
    assert!(
        report.contains("unresolved runs: r1: hash mismatch: coverage.jsonl"),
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
    let msg = seeds_cmd(&f.db, CORP, &out, None).unwrap();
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
    let msg = seeds_cmd(&f.db, CORP, &out, None).unwrap();
    assert!(msg.contains("no hidden code"), "{msg}");
    assert!(!out.exists(), "no file is written");
}

fn hidden_code_at(id: &str, entry: u64) -> RunSpec {
    RunSpec::new(id, CART)
        .executes(&[0x1000, entry, entry + 4], 10)
        .edge(0x1004, entry, 12)
}

fn read_seeds(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn seed<'a>(v: &'a Value, list: &str, address: &str) -> Option<&'a Value> {
    v[list]
        .as_array()
        .and_then(|a| a.iter().find(|s| s["address"] == address))
}

#[test]
fn seeds_accumulate_across_rounds_so_the_loop_converges() {
    let f = Fixture::new();
    runs_add(&f.db, CORP, &[f.run(&hidden_code_at("ra", 0x1800))]).unwrap();
    build_cmd(&f.db, CORP, &f.config()).unwrap();
    let out = f.scratch.path().join("seeds.json");
    seeds_cmd(&f.db, CORP, &out, None).unwrap();
    let v = read_seeds(&out);
    assert_eq!(v["round"], 1, "{v}");
    assert_eq!(seed(&v, "seeds", "0x001800").unwrap()["first_round"], 1);

    // The decompiler made 0x1800 a routine, so a rebuild with new evidence
    // no longer has hidden code there; only the new region is hidden.
    runs_remove(&f.db, CORP, "ra").unwrap();
    runs_add(&f.db, CORP, &[f.run(&hidden_code_at("rb", 0x1900))]).unwrap();
    build_cmd(&f.db, CORP, &f.config()).unwrap();
    let msg = seeds_cmd(&f.db, CORP, &out, None).unwrap();
    assert!(!msg.contains("converged"), "{msg}");

    let v = read_seeds(&out);
    assert_eq!(v["round"], 2, "{v}");
    assert_eq!(
        seed(&v, "seeds", "0x001800").expect("round-1 seed is kept")["first_round"],
        1,
        "{v}"
    );
    assert_eq!(
        seed(&v, "seeds", "0x001900").expect("new seed")["first_round"],
        2,
        "{v}"
    );
    assert_eq!(v["seeds"].as_array().unwrap().len(), 2, "{v}");
}

#[test]
fn seeds_with_nothing_new_say_the_loop_has_converged_and_keep_the_round() {
    let f = Fixture::new();
    runs_add(&f.db, CORP, &[f.run(&hidden_code())]).unwrap();
    build_cmd(&f.db, CORP, &f.config()).unwrap();
    let out = f.scratch.path().join("seeds.json");
    seeds_cmd(&f.db, CORP, &out, None).unwrap();
    let before = read_seeds(&out);

    let msg = seeds_cmd(&f.db, CORP, &out, None).unwrap();
    assert!(
        msg.contains("no new seeds") && msg.contains("converged"),
        "{msg}"
    );
    let after = read_seeds(&out);
    assert_eq!(after["round"], before["round"], "{after}");
    assert_eq!(after["seeds"], before["seeds"], "{after}");
}

#[test]
fn when_every_seed_failed_the_file_is_rewritten_with_no_seeds_and_the_command_fails() {
    let f = Fixture::new();
    runs_add(&f.db, CORP, &[f.run(&hidden_code())]).unwrap();
    build_cmd(&f.db, CORP, &f.config()).unwrap();
    let out = f.scratch.path().join("seeds.json");
    seeds_cmd(&f.db, CORP, &out, None).unwrap();

    // The decompiler could not make a routine at 0x1800.
    let mut v = read_seeds(&out);
    v["seeds"][0]["failed"] = json!(true);
    std::fs::write(&out, v.to_string()).unwrap();

    // The region still points at 0x1800.
    let err = seeds_cmd(&f.db, CORP, &out, None).unwrap_err().to_string();
    assert!(err.contains("could not be made a routine"), "{err}");
    assert!(err.contains("empty"), "{err}");
    let v = read_seeds(&out);
    assert!(v["seeds"].as_array().unwrap().is_empty(), "{v}");
    assert!(seed(&v, "failed", "0x001800").is_some(), "{v}");
}

/// Two hidden regions (0x1800, 0x1900) and a seeds file proposing both.
fn two_seeds() -> (Fixture, PathBuf) {
    let f = Fixture::new();
    runs_add(
        &f.db,
        CORP,
        &[
            f.run(&hidden_code_at("ra", 0x1800)),
            f.run(&hidden_code_at("rb", 0x1900)),
        ],
    )
    .unwrap();
    build_cmd(&f.db, CORP, &f.config()).unwrap();
    let out = f.scratch.path().join("seeds.json");
    seeds_cmd(&f.db, CORP, &out, None).unwrap();
    assert_eq!(read_seeds(&out)["seeds"].as_array().unwrap().len(), 2);
    (f, out)
}

fn manifest(f: &Fixture, body: Value) -> PathBuf {
    let p = f.scratch.path().join("decompile-manifest.json");
    std::fs::write(&p, body.to_string()).unwrap();
    p
}

#[test]
fn failed_from_moves_the_targets_a_decompile_manifest_lists_to_the_failed_list() {
    let forms = [
        json!({"failed": ["0x001800"]}),
        json!({"failed": [{"address": "0x001800", "reason": "no code"}]}),
        json!({"failed": [{"target": "0x1800"}]}),
        json!({"failed_targets": ["0x001800"]}),
    ];
    for body in forms {
        let (f, out) = two_seeds();
        let m = manifest(&f, body.clone());
        let msg = seeds_cmd(&f.db, CORP, &out, Some(&m)).unwrap();
        assert!(msg.contains("could not be made a routine"), "{body}: {msg}");

        let v = read_seeds(&out);
        let failed = seed(&v, "failed", "0x001800")
            .unwrap_or_else(|| panic!("{body}: 0x001800 not in failed: {v}"));
        assert_eq!(failed["failed"], true, "{body}: {v}");
        assert!(seed(&v, "seeds", "0x001800").is_none(), "{body}: {v}");
        assert!(seed(&v, "seeds", "0x001900").is_some(), "{body}: {v}");
    }
}

#[test]
fn failed_from_is_not_proposed_again_on_the_next_round() {
    let (f, out) = two_seeds();
    let m = manifest(&f, json!({"failed": ["0x001800"]}));
    seeds_cmd(&f.db, CORP, &out, Some(&m)).unwrap();
    let msg = seeds_cmd(&f.db, CORP, &out, None).unwrap();
    assert!(msg.contains("no new seeds"), "{msg}");
    let v = read_seeds(&out);
    assert!(seed(&v, "failed", "0x001800").is_some(), "{v}");
    assert!(seed(&v, "seeds", "0x001800").is_none(), "{v}");
}

#[test]
fn failed_from_with_every_seed_failed_empties_the_seeds_and_fails() {
    let (f, out) = two_seeds();
    let m = manifest(&f, json!({"failed": ["0x001800", {"address": "0x001900"}]}));
    let err = seeds_cmd(&f.db, CORP, &out, Some(&m))
        .unwrap_err()
        .to_string();
    assert!(err.contains("could not be made a routine"), "{err}");
    let v = read_seeds(&out);
    assert!(v["seeds"].as_array().unwrap().is_empty(), "{v}");
    assert!(seed(&v, "failed", "0x001800").is_some(), "{v}");
    assert!(seed(&v, "failed", "0x001900").is_some(), "{v}");
}

#[test]
fn failed_from_an_unreadable_or_listless_manifest_is_an_error_and_changes_nothing() {
    let (f, out) = two_seeds();
    let before = std::fs::read(&out).unwrap();
    let missing = f.scratch.path().join("nope.json");
    assert!(seeds_cmd(&f.db, CORP, &out, Some(&missing)).is_err());
    let listless = manifest(&f, json!({"ok": true}));
    assert!(seeds_cmd(&f.db, CORP, &out, Some(&listless)).is_err());
    assert_eq!(std::fs::read(&out).unwrap(), before);
}

#[test]
fn seeds_need_a_build() {
    let f = Fixture::new();
    let out = f.scratch.path().join("seeds.json");
    assert!(seeds_cmd(&f.db, CORP, &out, None).is_err());
    assert!(!out.exists());
}

// ── claims: `kb fact`, entity markers and the MCP surface ────────────────────
//
// An indexed corpus (so routines and variables are entities) with facts, a
// claims file next to the config and one run. `routine.weapon` is verified
// by a check; `var.flow` is confirmed in the facts but has no check, so it is
// inferred.

mod claims {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use callimachus_adapter_binexport::{BinExportAdapter, merge_platform_config};
    use callimachus_core::QueryService;
    use callimachus_core::corrections::CorrectionsEngine;
    use callimachus_core::corrections::fact_import::import;
    use callimachus_core::indexing::{IndexOptions, IndexPipeline};
    use callimachus_core::query::EntityInput;
    use callimachus_core::storage::{SqliteBackend, StorageBackend};
    use callimachus_core::types::{Corpus, EntityPurpose, Pass, ToolResult};
    use callimachus_llm::DryRunProvider;
    use serde_json::{Value, json};

    use super::kb_runs::RunSpec;
    use super::{CART, CORP, write};
    use crate::commands::inspect::entity_text;
    use crate::commands::kb::{build_cmd, fact_cmd, runs_add, runs_remove};

    fn write_bundle(root: &Path) {
        write(
            root,
            "manifest.json",
            &json!({
                "format": 1, "kind": "binary-export",
                "platform": {"id": "toy16", "profile_sha256": "abc123", "cpu": "toycpu", "address_bits": 24},
                "cartridge": {"sha256": CART, "size": 8192},
                "tools": {"decompiler": "d", "exporter": "e"}, "rounds": 1,
                "counts": {"functions": 2, "decompile_failed": 1, "ram": 1}
            })
            .to_string(),
        );
        write(
            root,
            "functions.jsonl",
            &[
                json!({"address":"0x001000","name":"weapon","size":32,"c":"c/00001000.c","asm":"asm/00001000.s",
                       "decompile_ok":true,"discovered_by":["analysis"],"ranges":[["0x001000","0x00101f"]]}),
                json!({"address":"0x002000","name":"helper","size":16,"c":null,"asm":"asm/00002000.s",
                       "decompile_ok":false,"discovered_by":["vector"]}),
            ]
            .iter()
            .map(|r| format!("{r}\n"))
            .collect::<String>(),
        );
        write(
            root,
            "c/00001000.c",
            "void weapon(void)\n{\n  RAM_ff0010 = 1;\n  return;\n}\n",
        );
        write(
            root,
            "asm/00001000.s",
            "001000\t4e71\tnop\n001002\t4e75\trts\n",
        );
        write(root, "asm/00002000.s", "002000\t4e75\trts\n");
        write(
            root,
            "ram.jsonl",
            &json!({"address":"0xff0010","name":"RAM_ff0010","readers":[],"writers":["0x001000"]})
                .to_string(),
        );
        write(
            root,
            "blocks.jsonl",
            &[
                ("0x001000", "0x001000", "0x001008", "0x001009"),
                ("0x001000", "0x00100a", "0x001012", "0x001013"),
                ("0x001000", "0x001014", "0x00101c", "0x00101f"),
                ("0x002000", "0x002000", "0x00200e", "0x00200f"),
            ]
            .iter()
            .map(|(f, s, l, e)| {
                format!(
                    "{}\n",
                    json!({"function":f,"start":s,"last":l,"end":e,"instructions":3,"succ":[],"indirect":false})
                )
            })
            .collect::<String>(),
        );
    }

    struct Indexed {
        _bundle: tempfile::TempDir,
        scratch: tempfile::TempDir,
        db: Arc<SqliteBackend>,
    }

    impl Indexed {
        fn config(&self) -> PathBuf {
            self.scratch.path().join("kb").join("kb.json")
        }

        fn query(&self) -> QueryService {
            let engine = CorrectionsEngine::load(self.db.as_ref(), CORP).unwrap();
            QueryService::with_corrections(self.db.clone(), engine)
        }

        fn entity_text(&self, name: &str) -> String {
            match self.query().entity(EntityInput {
                corpus_id: CORP.into(),
                name_or_id: name.into(),
                kind: None,
            }) {
                ToolResult::Ok(s) => entity_text(&s.data),
                other => panic!("{other:?}"),
            }
        }

        fn fact(&self, fact: &str, require: Option<&str>, json: bool) -> (String, i32) {
            fact_cmd(self.db.as_ref(), CORP, fact, require, json)
                .unwrap_or_else(|e| panic!("{e:#}"))
        }
    }

    /// R1 runs the weapon's first two blocks in play (flow 4).
    fn r1() -> RunSpec {
        RunSpec::new("r1", CART)
            .watching("flow", Some(0xff_0010), true)
            .state(0, json!({"flow": 4}))
            .executes_in(0, &[0x1000, 0x100a], 100)
    }

    /// Index, import facts, write `kb/kb.json` and `kb/claims.json`, register
    /// the runs, seed an LLM purpose for `helper`, build.
    async fn indexed(claims: Value, runs: &[RunSpec]) -> Indexed {
        let bundle = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        write_bundle(bundle.path());
        let db = Arc::new(SqliteBackend::open_in_memory().unwrap());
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
        IndexPipeline {
            db: db.clone(),
            adapter: Arc::new(BinExportAdapter::new()),
            llm: Arc::new(DryRunProvider::new()),
            embedder: None,
        }
        .run(
            &db.corpus_require(CORP).unwrap(),
            IndexOptions {
                passes: vec![Pass::Chunk, Pass::Structure],
                ..IndexOptions::default()
            },
        )
        .await
        .unwrap();

        let facts = scratch.path().join("facts.json");
        std::fs::write(
            &facts,
            json!({"format": 1, "facts": [
                {"id": "routine.weapon", "kind": "routine", "topic": "weapons", "summary": "Fires the weapon",
                 "data": {"space": "rom", "address": "0x001000", "role": "fires"},
                 "confidence": "confirmed", "evidence": ["test"]},
                {"id": "var.flow", "kind": "variable", "topic": "flow", "summary": "Game flow",
                 "data": {"space": "wram", "address": "0xff0010", "size": 1},
                 "confidence": "confirmed", "evidence": ["test"]}
            ]})
            .to_string(),
        )
        .unwrap();
        import(db.as_ref(), CORP, &[facts], false).unwrap();

        let fx = Indexed {
            _bundle: bundle,
            scratch,
            db,
        };
        let kb = fx.scratch.path().join("kb");
        std::fs::create_dir_all(&kb).unwrap();
        std::fs::write(kb.join("claims.json"), claims.to_string()).unwrap();
        std::fs::write(
            fx.config(),
            json!({"format": 1, "player_facing_topics": ["weapons"],
                   "states": [{"name": "play", "when": {"var": "var.flow", "eq": 4}}],
                   "claims": ["claims.json"]})
            .to_string(),
        )
        .unwrap();

        let helper = match fx.query().entity(EntityInput {
            corpus_id: CORP.into(),
            name_or_id: "helper".into(),
            kind: None,
        }) {
            ToolResult::Ok(s) => s.data.entity.id.clone(),
            other => panic!("{other:?}"),
        };
        fx.db
            .purpose_upsert(&EntityPurpose {
                entity_id: helper,
                corpus_id: CORP.into(),
                purpose: "Resets the frame counter".into(),
                model: "toy-model".into(),
                model_tier: "unknown".into(),
                generated_at: "2026-01-01T00:00:00Z".into(),
                provenance: None,
                grounding_hash: None,
            })
            .unwrap();

        for spec in runs {
            let dir = spec.write(&fx.scratch.path().join("runs"));
            runs_add(fx.db.as_ref(), CORP, &[dir]).unwrap();
        }
        build_cmd(fx.db.as_ref(), CORP, &fx.config()).unwrap_or_else(|e| panic!("{e:#}"));
        fx
    }

    fn weapon_verified() -> Value {
        json!({"format": 1, "checks": [
            {"fact": "routine.weapon", "check": {"executes": {"at": ["0x001000"]}}}
        ]})
    }

    // ── kb fact ──────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn kb_fact_require_verified_refuses_another_status_with_exit_code_3() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        let (text, code) = fx.fact("var.flow", Some("verified"), false);
        assert_eq!(text, "refused: var.flow is inferred\n");
        assert_eq!(code, 3);
    }

    #[tokio::test]
    async fn kb_fact_require_verified_prints_a_verified_fact_with_exit_code_0() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        let (text, code) = fx.fact("routine.weapon", Some("verified"), false);
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("routine.weapon"), "{text}");
        assert!(text.contains("verified"), "{text}");
        assert!(text.contains("r1"), "names the run behind it: {text}");
    }

    #[tokio::test]
    async fn kb_fact_without_require_prints_any_status() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        let (text, code) = fx.fact("var.flow", None, false);
        assert_eq!(code, 0);
        assert!(
            text.contains("var.flow") && text.contains("inferred"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn kb_fact_accepts_an_address() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        let (text, code) = fx.fact("0x001000", None, false);
        assert_eq!(code, 0);
        assert!(text.contains("routine.weapon"), "{text}");
    }

    #[tokio::test]
    async fn kb_fact_json_carries_the_status_and_observations() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        let (text, code) = fx.fact("routine.weapon", None, true);
        assert_eq!(code, 0);
        let v: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
        assert_eq!(v["status"], "verified", "{v}");
        let obs = v["observations"]
            .as_array()
            .unwrap_or_else(|| panic!("{v}"));
        assert_eq!(obs[0]["run"], "r1");
        assert_eq!(obs[0]["file"], "coverage.jsonl");

        let (text, code) = fx.fact("var.flow", Some("verified"), true);
        assert_eq!(code, 3);
        let v: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
        assert_eq!(
            v,
            json!({"refused": {"fact": "var.flow", "status": "inferred"}})
        );
    }

    #[tokio::test]
    async fn kb_fact_for_an_unknown_id_is_an_error() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        match fact_cmd(fx.db.as_ref(), CORP, "var.ghost", None, false) {
            Err(_) => {}
            Ok((text, code)) => assert_ne!(code, 0, "{text}"),
        }
    }

    // ── entity text markers ──────────────────────────────────────────────────

    fn fact_line<'a>(text: &'a str, id: &str) -> &'a str {
        text.lines()
            .find(|l| l.contains(&format!("fact: {id} ")))
            .unwrap_or_else(|| panic!("no fact line for {id}:\n{text}"))
    }

    #[tokio::test]
    async fn after_a_build_a_confirmed_fact_without_observation_is_marked_inferred() {
        let fx = indexed(json!({"format": 1}), &[r1()]).await;
        let text = fx.entity_text("weapon");
        let line = fact_line(&text, "routine.weapon");
        assert!(line.contains("(inferred)"), "{text}");
        assert!(
            !line.contains("(confirmed)"),
            "the status replaces the label: {text}"
        );
    }

    #[tokio::test]
    async fn a_verified_fact_is_unmarked_and_a_contradicted_one_is_marked() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        let line = fact_line(&fx.entity_text("weapon"), "routine.weapon").to_string();
        for tag in ["(inferred)", "(contradicted)", "(open)", "(perturbed"] {
            assert!(!line.contains(tag), "verified is unmarked: {line}");
        }

        let fx = indexed(
            json!({"format": 1, "checks": [
                {"fact": "routine.weapon",
                 "check": {"executes_only_when": {"at": ["0x001000"], "when": {"var": "var.flow", "eq": 2}}}}
            ]}),
            &[r1()],
        )
        .await;
        let text = fx.entity_text("weapon");
        assert!(
            fact_line(&text, "routine.weapon").contains("(contradicted)"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_fact_seen_only_in_perturbed_runs_says_how_many() {
        let fx = indexed(
            json!({"format": 1, "checks": [
                {"fact": "routine.weapon", "check": {"executes": {"at": ["0x001000"]}},
                 "depends_on": ["var.flow"]}
            ]}),
            // `poked` writes 0xff0010, the flow variable.
            &[r1().poked()],
        )
        .await;
        let text = fx.entity_text("weapon");
        let line = fact_line(&text, "routine.weapon");
        assert!(line.contains("(perturbed: 1 run"), "{text}");
        assert!(line.contains("(inferred)"), "{text}");
    }

    #[tokio::test]
    async fn llm_purposes_are_tagged_inferred_in_entity_text() {
        let fx = indexed(json!({"format": 1}), &[r1()]).await;
        let text = fx.entity_text("helper");
        let line = text
            .lines()
            .find(|l| l.contains("Resets the frame counter"))
            .unwrap_or_else(|| panic!("the purpose is shown:\n{text}"));
        assert!(line.contains("(inferred)"), "{text}");
    }

    // ── MCP ──────────────────────────────────────────────────────────────────

    async fn call(fx: &Indexed, tool: &str, args: Value) -> Value {
        let backend: Arc<dyn StorageBackend> = fx.db.clone();
        let out = callimachus_mcp::dispatch::dispatch(&fx.query(), &backend, tool, args).await;
        assert_eq!(out["ok"], true, "{tool}: {out}");
        out["data"].clone()
    }

    #[tokio::test]
    async fn mcp_list_facts_with_require_status_refuses_item_by_item() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        let data = call(
            &fx,
            "list_facts",
            json!({"corpus_id": CORP, "require_status": "verified"}),
        )
        .await;
        let items = data["facts"].as_array().unwrap_or_else(|| panic!("{data}"));
        let weapon = items
            .iter()
            .find(|f| f["id"] == "routine.weapon")
            .unwrap_or_else(|| panic!("{data}"));
        assert_eq!(weapon["status"], "verified");
        assert!(!weapon["observations"].as_array().unwrap().is_empty());
        assert!(
            items
                .iter()
                .any(|f| f["refused"] == json!({"fact": "var.flow", "status": "inferred"})),
            "{data}"
        );
    }

    #[tokio::test]
    async fn mcp_list_facts_without_require_status_gives_every_fact_its_status() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        let data = call(&fx, "list_facts", json!({"corpus_id": CORP})).await;
        let items = data["facts"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|f| f["status"].is_string()), "{data}");
    }

    #[tokio::test]
    async fn mcp_fact_tool_answers_and_refuses() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        let ok = call(
            &fx,
            "fact",
            json!({"corpus_id": CORP, "fact": "routine.weapon", "require_status": "verified"}),
        )
        .await;
        assert_eq!(ok["status"], "verified", "{ok}");
        let refused = call(
            &fx,
            "fact",
            json!({"corpus_id": CORP, "fact": "var.flow", "require_status": "verified"}),
        )
        .await;
        assert_eq!(
            refused,
            json!({"refused": {"fact": "var.flow", "status": "inferred"}})
        );
        assert!(
            callimachus_mcp::tools::tools_list_json()
                .iter()
                .any(|t| t["name"] == "fact"),
            "the fact tool is listed"
        );
    }
    // ── stale builds ─────────────────────────────────────────────────────────

    /// Re-import the facts with `routine.weapon` edited (or retracted).
    fn change_weapon(fx: &Indexed, retract: bool) {
        let mut facts = vec![
            json!({"id": "var.flow", "kind": "variable", "topic": "flow",
            "summary": "Game flow",
            "data": {"space": "wram", "address": "0xff0010", "size": 1},
            "confidence": "confirmed", "evidence": ["test"]}),
        ];
        if !retract {
            facts.push(
                json!({"id": "routine.weapon", "kind": "routine", "topic": "weapons",
                "summary": "Fires the weapon, twice",
                "data": {"space": "rom", "address": "0x001000", "role": "fires"},
                "confidence": "confirmed", "evidence": ["test"]}),
            );
        }
        let p = fx.scratch.path().join("facts2.json");
        std::fs::write(&p, json!({"format": 1, "facts": facts}).to_string()).unwrap();
        import(fx.db.as_ref(), CORP, &[p], true).unwrap();
    }

    #[tokio::test]
    async fn kb_fact_require_refuses_a_fact_edited_after_the_build_with_exit_code_3() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        change_weapon(&fx, false);
        let (text, code) = fx.fact("routine.weapon", Some("verified"), false);
        assert_eq!(code, 3, "{text}");
        assert!(
            text.starts_with("refused: routine.weapon is stale: "),
            "{text}"
        );
        assert!(text.ends_with("; stale build: rebuild\n"), "{text}");

        let (text, code) = fx.fact("routine.weapon", Some("verified"), true);
        assert_eq!(code, 3);
        let v: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
        assert_eq!(v["refused"]["status"], "stale", "{v}");
        assert!(
            v["refused"]["reason"]
                .as_str()
                .is_some_and(|r| r.contains("stale build: rebuild")),
            "{v}"
        );
    }

    #[tokio::test]
    async fn kb_fact_without_require_shows_a_stale_fact_as_stale_with_its_build_status() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        change_weapon(&fx, false);
        let (text, code) = fx.fact("routine.weapon", None, true);
        assert_eq!(code, 0);
        let v: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
        assert_eq!(v["status"], "stale", "{v}");
        assert_eq!(v["build_status"], "verified", "{v}");
        assert!(v["stale"].as_str().is_some_and(|s| !s.is_empty()), "{v}");
        let (text, _) = fx.fact("routine.weapon", None, false);
        assert!(text.contains("stale build: rebuild"), "{text}");
    }

    #[tokio::test]
    async fn kb_fact_refuses_a_fact_retracted_after_the_build() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        change_weapon(&fx, true);
        let (text, code) = fx.fact("routine.weapon", Some("verified"), false);
        assert_eq!(code, 3, "{text}");
        assert!(
            text.contains("is stale") && text.contains("retracted"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn kb_fact_refuses_a_verified_fact_whose_run_folder_was_deleted() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        std::fs::remove_dir_all(fx.scratch.path().join("runs").join("r1")).unwrap();
        let (text, code) = fx.fact("routine.weapon", Some("verified"), false);
        assert_eq!(code, 3, "{text}");
        assert!(text.contains("is stale") && text.contains("r1"), "{text}");
    }

    #[tokio::test]
    async fn kb_fact_passes_again_after_a_rebuild_clears_the_stale_status() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        change_weapon(&fx, false);
        assert_eq!(fx.fact("routine.weapon", Some("verified"), false).1, 3);
        build_cmd(fx.db.as_ref(), CORP, &fx.config()).unwrap();
        assert_eq!(fx.fact("routine.weapon", Some("verified"), false).1, 0);
    }

    #[tokio::test]
    async fn mcp_list_facts_refuses_a_stale_fact_with_status_stale() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        change_weapon(&fx, false);
        let data = call(
            &fx,
            "list_facts",
            json!({"corpus_id": CORP, "require_status": "verified"}),
        )
        .await;
        let items = data["facts"].as_array().unwrap();
        assert!(
            items
                .iter()
                .any(|f| f["refused"]["fact"] == "routine.weapon"
                    && f["refused"]["status"] == "stale"),
            "{data}"
        );
    }

    // ── stale builds: runs, config and claims files ──────────────────────────

    fn assert_refused_as_stale(fx: &Indexed) {
        let (text, code) = fx.fact("routine.weapon", Some("verified"), false);
        assert_eq!(code, 3, "{text}");
        assert!(
            text.starts_with("refused: routine.weapon is stale: "),
            "{text}"
        );
        assert!(text.ends_with("; stale build: rebuild\n"), "{text}");
        let (text, code) = fx.fact("routine.weapon", Some("verified"), true);
        assert_eq!(code, 3, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
        assert_eq!(v["refused"]["status"], "stale", "{v}");
    }

    fn assert_passes(fx: &Indexed) {
        let (text, code) = fx.fact("routine.weapon", Some("verified"), false);
        assert_eq!(code, 0, "{text}");
    }

    #[tokio::test]
    async fn kb_fact_require_passes_while_nothing_the_build_read_has_changed() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        assert_passes(&fx);
    }

    #[tokio::test]
    async fn kb_fact_require_refuses_after_a_run_is_registered_and_passes_after_a_rebuild() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        let other = RunSpec::new("r2", CART).executes_in(0, &[0x1014], 30);
        let dir = other.write(&fx.scratch.path().join("runs"));
        runs_add(fx.db.as_ref(), CORP, &[dir]).unwrap();
        assert_refused_as_stale(&fx);
        build_cmd(fx.db.as_ref(), CORP, &fx.config()).unwrap();
        assert_passes(&fx);
    }

    #[tokio::test]
    async fn kb_fact_require_refuses_after_a_run_is_removed() {
        let other = RunSpec::new("r2", CART).executes_in(0, &[0x1014], 30);
        let fx = indexed(weapon_verified(), &[r1(), other]).await;
        assert_passes(&fx);
        runs_remove(fx.db.as_ref(), CORP, "r2").unwrap();
        assert_refused_as_stale(&fx);
    }

    #[tokio::test]
    async fn kb_fact_require_refuses_after_the_config_file_is_edited() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        let mut cfg: Value = serde_json::from_slice(&std::fs::read(fx.config()).unwrap()).unwrap();
        cfg["player_facing_topics"] = json!(["weapons", "flow"]);
        std::fs::write(fx.config(), cfg.to_string()).unwrap();
        assert_refused_as_stale(&fx);
        build_cmd(fx.db.as_ref(), CORP, &fx.config()).unwrap();
        assert_passes(&fx);
    }

    #[tokio::test]
    async fn kb_fact_require_refuses_after_a_claims_file_is_edited() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        std::fs::write(
            fx.config().with_file_name("claims.json"),
            json!({"format": 1, "checks": [
                {"fact": "routine.weapon", "check": {"executes": {"at": ["0x001000", "0x00100a"]}}}
            ]})
            .to_string(),
        )
        .unwrap();
        assert_refused_as_stale(&fx);
        build_cmd(fx.db.as_ref(), CORP, &fx.config()).unwrap();
        assert_passes(&fx);
    }

    #[tokio::test]
    async fn mcp_fact_tool_refuses_a_verified_fact_after_a_run_is_registered() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        let other = RunSpec::new("r2", CART).executes_in(0, &[0x1014], 30);
        let dir = other.write(&fx.scratch.path().join("runs"));
        runs_add(fx.db.as_ref(), CORP, &[dir]).unwrap();
        let data = call(
            &fx,
            "fact",
            json!({"corpus_id": CORP, "fact": "routine.weapon", "require_status": "verified"}),
        )
        .await;
        assert_eq!(data["refused"]["status"], "stale", "{data}");
    }

    // ── interior about, staleness cache, symlinked config (#98 leftovers) ────

    #[tokio::test]
    async fn a_claim_about_an_address_inside_a_routine_anchors_to_that_routine() {
        let mut c = json!({"id": "survey.interior", "origin": "survey", "topic": "weapons",
                           "text": "Something inside the weapon routine"});
        c["about"] = json!(["0x001004"]); // not the entry 0x001000
        let fx = indexed(json!({"format": 1, "claims": [c]}), &[r1()]).await;
        let (s, _) = callimachus_core::kb::build::latest(fx.db.as_ref(), CORP)
            .unwrap()
            .unwrap();
        let claim = s.claim("survey.interior").expect("claim");
        assert_eq!(claim.anchors, vec![format!("{CORP}:0x1000")]);
        assert!(
            claim.unresolved_about.is_empty(),
            "{:?}",
            claim.unresolved_about
        );
    }

    /// Push a file's modification time forward so a cache keyed by mtime sees
    /// the edit whatever the filesystem's timestamp granularity.
    fn bump_mtime(path: &Path) {
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        let now = std::fs::metadata(path).unwrap().modified().unwrap();
        f.set_modified(now + std::time::Duration::from_secs(5))
            .unwrap();
    }

    async fn refused_status(fx: &Indexed, q: &QueryService) -> Value {
        let backend: Arc<dyn StorageBackend> = fx.db.clone();
        let out = callimachus_mcp::dispatch::dispatch(
            q,
            &backend,
            "fact",
            json!({"corpus_id": CORP, "fact": "routine.weapon", "require_status": "verified"}),
        )
        .await;
        out["data"].clone()
    }

    #[tokio::test]
    async fn an_unchanged_repeat_query_gives_the_same_answer() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        let q = fx.query();
        let first = refused_status(&fx, &q).await;
        let second = refused_status(&fx, &q).await;
        assert_eq!(first, second);
        assert!(first.get("refused").is_none(), "{first}");
    }

    #[tokio::test]
    async fn a_claims_file_edited_after_a_query_makes_the_next_query_stale() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        let q = fx.query();
        assert!(refused_status(&fx, &q).await.get("refused").is_none());

        let claims = fx.config().with_file_name("claims.json");
        std::fs::write(
            &claims,
            json!({"format": 1, "checks": [
                {"fact": "routine.weapon", "check": {"executes": {"at": ["0x001000", "0x00100a"]}}}
            ]})
            .to_string(),
        )
        .unwrap();
        bump_mtime(&claims);
        let data = refused_status(&fx, &q).await;
        assert_eq!(data["refused"]["status"], "stale", "{data}");
    }

    #[tokio::test]
    async fn a_config_file_edited_after_a_query_makes_the_next_query_stale() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        let q = fx.query();
        assert!(refused_status(&fx, &q).await.get("refused").is_none());

        let mut cfg: Value = serde_json::from_slice(&std::fs::read(fx.config()).unwrap()).unwrap();
        cfg["player_facing_topics"] = json!(["weapons", "flow"]);
        std::fs::write(fx.config(), cfg.to_string()).unwrap();
        bump_mtime(&fx.config());
        let data = refused_status(&fx, &q).await;
        assert_eq!(data["refused"]["status"], "stale", "{data}");
    }

    #[tokio::test]
    async fn a_config_reached_through_a_symlink_builds_and_is_not_stale_afterwards() {
        let fx = indexed(weapon_verified(), &[r1()]).await;
        // The config lives in `real/`; the symlink and the claims file are in `link/`.
        let real = fx.scratch.path().join("real");
        let link = fx.scratch.path().join("link");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(&link).unwrap();
        std::fs::write(
            real.join("kb.json"),
            json!({"format": 1, "player_facing_topics": ["weapons"],
                   "states": [{"name": "play", "when": {"var": "var.flow", "eq": 4}}],
                   "claims": ["claims.json"]})
            .to_string(),
        )
        .unwrap();
        std::fs::write(link.join("claims.json"), weapon_verified().to_string()).unwrap();
        std::os::unix::fs::symlink(real.join("kb.json"), link.join("kb.json")).unwrap();
        assert!(!real.join("claims.json").exists());

        build_cmd(fx.db.as_ref(), CORP, &link.join("kb.json")).unwrap_or_else(|e| panic!("{e:#}"));

        let cfg = fx.db.corpus_require(CORP).unwrap().config;
        let given = cfg["kb_config_path"].as_str().unwrap();
        let canonical = cfg["kb_config_real_path"].as_str().unwrap();
        assert!(given.ends_with("link/kb.json"), "{given}");
        assert!(canonical.ends_with("real/kb.json"), "{canonical}");

        assert_passes(&fx);
        let q = fx.query();
        assert!(refused_status(&fx, &q).await.get("refused").is_none());
    }
}
