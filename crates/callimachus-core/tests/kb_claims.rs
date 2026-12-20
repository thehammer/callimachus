//! Knowledge base, part two: claims, statuses, checks and perturbation.
//!
//! Pure tests over `join` + `status::apply`: hand-built code map, facts,
//! claims files and evidence runs. Fictional platform `toy16`, fictional
//! addresses and variables; nothing here names a real program.
//!
//! Every claim gets exactly one status: verified, inferred, contradicted or
//! open. A counted contradicting observation wins; else a counted supporting
//! one verifies; else the claim keeps its base status. Observations from runs
//! poked on a variable the claim depends on are shown, never counted.

#[path = "common/kb_runs.rs"]
mod kb_runs;

use std::collections::BTreeSet;

use callimachus_core::corrections::FactRecord;
use callimachus_core::kb::checks::CheckContext;
use callimachus_core::kb::claims::{ClaimSet, ClaimsContext, ClaimsError, parse_reasons};
use callimachus_core::kb::config::KbConfig;
use callimachus_core::kb::coverage::{FactInput, JoinInput, RunInput, join};
use callimachus_core::kb::evidence::load_run;
use callimachus_core::kb::report::{self, ExpandOptions};
use callimachus_core::kb::snapshot::{ClaimEntry, Effect, EvidenceRecord, Status};
use callimachus_core::kb::status::{self, ClaimsInput, LlmArtifacts};
use callimachus_core::kb::{CodeBlock, CodeFunction, CodeMap, CodeTable, Snapshot};
use kb_runs::RunSpec;
use serde_json::{Value, json};

const CART: &str = "aa11bb22cc33";
const CORP: &str = "toy";

// ── Addresses of the toy program ─────────────────────────────────────────────

/// "weapon": three blocks.
const WEAPON: u64 = 0x1000;
/// "enemy_fire": two blocks; reads the jump table.
const ENEMY_FIRE: u64 = 0x2000;
/// "bomb": one block; its range is larger than its block. Reads the big table.
const BOMB: u64 = 0x3000;

const JUMP_TABLE: u64 = 0x9000;
const BIG_TABLE: u64 = 0xa000;
const BIG_TABLE_ENTRIES: u64 = 92;

/// Watched variables (fictional RAM).
const FLOW: u64 = 0xff_0010;
const DEAD: u64 = 0xff_0020;
const BOMBS: u64 = 0xff_0030;
const SHOT: u64 = 0xff_0040;
const LIVES: u64 = 0xff_0050;

/// Bit 5 of the input mask: button `b`.
const HELD_B: i64 = 0b10_0000;

// ── Builders ─────────────────────────────────────────────────────────────────

fn func(address: u64, name: &str, ranges: &[(u64, u64)]) -> CodeFunction {
    CodeFunction {
        entity_key: format!("0x{address:x}"),
        name: name.into(),
        address,
        ranges: ranges.to_vec(),
        has_c: true,
        vector: false,
    }
}

fn blk(function: u64, start: u64, end: u64) -> CodeBlock {
    CodeBlock {
        function,
        start,
        last: end.saturating_sub(1).max(start),
        end,
        instructions: 2,
        succ: vec![],
        indirect: false,
    }
}

fn code_map() -> CodeMap {
    CodeMap {
        functions: vec![
            func(WEAPON, "weapon", &[(0x1000, 0x101f)]),
            func(ENEMY_FIRE, "enemy_fire", &[(0x2000, 0x203f)]),
            func(BOMB, "bomb", &[(0x3000, 0x30ff)]),
        ],
        blocks: Some(vec![
            blk(WEAPON, 0x1000, 0x1009),
            blk(WEAPON, 0x100a, 0x1013),
            blk(WEAPON, 0x1014, 0x101f),
            blk(ENEMY_FIRE, 0x2000, 0x201f),
            blk(ENEMY_FIRE, 0x2020, 0x203f),
            blk(BOMB, 0x3000, 0x300f),
        ]),
        tables: vec![
            CodeTable {
                entity_key: "tbl_9000".into(),
                name: "TBL_9000".into(),
                address: JUMP_TABLE,
                kind: Some("code-pointers".into()),
                code: true,
                width: Some(4),
                count: Some(4),
                targets: Some(vec![Some(0x5000), Some(0x5010), Some(0x5020), Some(0x5030)]),
                readers: vec![ENEMY_FIRE],
            },
            CodeTable {
                entity_key: "tbl_a000".into(),
                name: "TBL_A000".into(),
                address: BIG_TABLE,
                kind: Some("code-pointers".into()),
                code: true,
                width: Some(4),
                count: Some(BIG_TABLE_ENTRIES),
                targets: Some(
                    (0..BIG_TABLE_ENTRIES)
                        .map(|i| Some(0x6000 + i * 0x10))
                        .collect(),
                ),
                readers: vec![BOMB],
            },
        ],
        fill: vec![],
        program_size: None,
        source_digest: "src".into(),
    }
}

fn entity(address: u64) -> String {
    format!("{CORP}:0x{address:x}")
}

fn fact_with(
    id: &str,
    kind: &str,
    topic: Option<&str>,
    confidence: &str,
    data: Value,
    anchors: &[String],
) -> FactInput {
    FactInput {
        fact: FactRecord {
            id: id.into(),
            kind: kind.into(),
            topic: topic.map(str::to_string),
            summary: format!("summary of {id}"),
            data,
            confidence: confidence.into(),
            evidence: vec!["test".into()],
            notes: None,
        },
        anchors: anchors.to_vec(),
    }
}

fn variable(id: &str, address: u64) -> FactInput {
    fact_with(
        id,
        "variable",
        Some("state"),
        "inferred",
        json!({"space": "wram", "address": format!("0x{address:06x}"), "size": 1}),
        &[format!("{CORP}:ram_{address:06x}")],
    )
}

fn variables() -> Vec<FactInput> {
    vec![
        variable("var.flow", FLOW),
        variable("var.dead", DEAD),
        variable("var.bombs", BOMBS),
        variable("var.shot", SHOT),
        variable("var.lives", LIVES),
    ]
}

/// One claims-file claim.
fn claim_json(id: &str, origin: &str, text: &str) -> Value {
    let mut c = json!({"id": id, "origin": origin, "topic": "weapons", "text": text});
    if origin == "external" {
        c["source"] = json!("instruction manual");
    }
    c
}

fn with_check(mut claim: Value, check: Value) -> Value {
    claim["check"] = check;
    claim
}

fn claims_file(claims: Vec<Value>, checks: Vec<Value>) -> Value {
    json!({"format": 1, "claims": claims, "checks": checks})
}

fn seg(first: u64, last: u64, state: u32, values: Value) -> Value {
    json!({"first": first, "last": last, "state": state, "values": values})
}

fn run(id: &str) -> RunSpec {
    RunSpec::new(id, CART)
}

/// A poke of one byte at `address`, naming `variables`.
fn poke(spec: RunSpec, address: u64, variables: &[&str]) -> RunSpec {
    let mut spec = spec;
    spec.pokes.push(json!({
        "address": format!("0x{address:06x}"), "size": 1, "value": 1,
        "first": 5, "last": 9000, "source": "invincible", "variables": variables
    }));
    spec
}

struct World {
    code: CodeMap,
    facts: Vec<FactInput>,
    config: Value,
    mask: Option<u64>,
    claims: Vec<(String, Value)>,
    reasons: Option<Value>,
    llm: LlmArtifacts,
}

struct Built {
    snapshot: Snapshot,
    /// Each run as loaded, for its file hashes.
    runs: Vec<RunInput>,
    _dir: tempfile::TempDir,
}

impl Built {
    fn sha256(&self, run: &str, file: &str) -> String {
        self.runs
            .iter()
            .find_map(|r| match r {
                RunInput::Resolved(r) if r.id == run => Some(r.files[file].sha256.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no run {run}"))
    }
}

impl World {
    fn new() -> Self {
        World {
            code: code_map(),
            facts: variables(),
            config: json!({"format": 1, "player_facing_topics": ["weapons"]}),
            mask: None,
            claims: vec![],
            reasons: None,
            llm: LlmArtifacts::default(),
        }
    }

    fn claims(mut self, file: Value) -> Self {
        self.claims.push(("claims.json".into(), file));
        self
    }

    fn config(&self) -> KbConfig {
        let facts = &self.facts;
        KbConfig::parse(self.config.to_string().as_bytes(), "kb.json", &|id| {
            facts
                .iter()
                .any(|f| f.fact.id == id && f.fact.kind == "variable")
        })
        .unwrap_or_else(|e| panic!("{e}"))
    }

    /// Parse the claims files as the build would.
    fn claim_set(&self, config: &KbConfig) -> Result<ClaimSet, ClaimsError> {
        let facts = &self.facts;
        let is_kind =
            |id: &str, kind: &str| facts.iter().any(|f| f.fact.id == id && f.fact.kind == kind);
        let is_variable = |id: &str| is_kind(id, "variable");
        let is_table = |id: &str| is_kind(id, "table");
        let is_fact = |id: &str| facts.iter().any(|f| f.fact.id == id);
        let ctx = ClaimsContext {
            check: CheckContext {
                config,
                is_variable: &is_variable,
                is_table: &is_table,
            },
            is_fact: &is_fact,
        };
        let mut set = ClaimSet::default();
        for (name, file) in &self.claims {
            set.add_file(file.to_string().as_bytes(), name, &ctx)?;
        }
        Ok(set)
    }

    /// An `about` entry: a routine address, a routine name or a fact id.
    fn resolve_about(&self, about: &str) -> Vec<String> {
        if let Some(hex) = about.strip_prefix("0x")
            && let Ok(a) = u64::from_str_radix(hex, 16)
        {
            // As the build does: an address inside a routine names that routine.
            return self
                .code
                .functions
                .iter()
                .find(|f| f.address == a)
                .or_else(|| self.code.functions.iter().find(|f| f.contains(a)))
                .map(|f| entity(f.address))
                .into_iter()
                .collect();
        }
        if let Some(f) = self.code.functions.iter().find(|f| f.name == about) {
            return vec![entity(f.address)];
        }
        self.facts
            .iter()
            .find(|f| f.fact.id == about)
            .map(|f| f.anchors.clone())
            .unwrap_or_default()
    }

    fn evaluate(&self, runs: &[RunInput]) -> Snapshot {
        let config = self.config();
        let set = self.claim_set(&config).unwrap_or_else(|e| panic!("{e}"));
        let reasons = match &self.reasons {
            Some(v) => parse_reasons(v.to_string().as_bytes(), "reasons.json")
                .unwrap_or_else(|e| panic!("{e}")),
            None => vec![],
        };
        let mut s = join(&JoinInput {
            corpus_id: CORP,
            code: &self.code,
            facts: &self.facts,
            edges: &[],
            config: &config,
            runs,
            address_mask: self.mask,
            input_digest: "digest0123456789abcdef".into(),
        });
        let resolve = |a: &str| self.resolve_about(a);
        status::apply(
            &mut s,
            &ClaimsInput {
                facts: &self.facts,
                claims: &set,
                reasons: &reasons,
                config: &config,
                runs,
                resolve_about: &resolve,
                llm: &self.llm,
            },
        );
        s
    }

    fn build(&self, specs: &[RunSpec]) -> Built {
        let dir = tempfile::tempdir().unwrap();
        let runs: Vec<RunInput> = specs
            .iter()
            .map(|s| {
                let path = s.write(dir.path());
                RunInput::Resolved(Box::new(
                    load_run(&path, Some(CART)).unwrap_or_else(|e| panic!("{}: {e}", s.id)),
                ))
            })
            .collect();
        Built {
            snapshot: self.evaluate(&runs),
            runs,
            _dir: dir,
        }
    }

    fn snapshot(&self, specs: &[RunSpec]) -> Snapshot {
        self.build(specs).snapshot
    }
}

fn claim<'a>(s: &'a Snapshot, id: &str) -> &'a ClaimEntry {
    s.claim(id)
        .unwrap_or_else(|| panic!("no claim {id}: {:?}", ids(s)))
}

fn ids(s: &Snapshot) -> Vec<&str> {
    s.claims.iter().map(|c| c.id.as_str()).collect()
}

fn review_kinds(s: &Snapshot, subject: &str) -> Vec<String> {
    s.review
        .iter()
        .filter(|r| r.subject == subject)
        .map(|r| r.kind.clone())
        .collect()
}

fn has_review(s: &Snapshot, kind: &str, subject: &str) -> bool {
    review_kinds(s, subject).iter().any(|k| k == kind)
}

fn counted(c: &ClaimEntry, effect: Effect) -> Vec<&EvidenceRecord> {
    c.evidence
        .iter()
        .filter(|e| !e.perturbed && e.effect == effect)
        .collect()
}

fn expand(s: &Snapshot, key: &str, opts: &ExpandOptions) -> Value {
    report::expand(s, key, opts).unwrap_or_else(|e| panic!("{key}: {e}"))
}

fn item_ids(v: &Value, field: &str) -> Vec<String> {
    v["items"]
        .as_array()
        .unwrap_or_else(|| panic!("no items: {v}"))
        .iter()
        .map(|i| i[field].as_str().unwrap_or_default().to_string())
        .collect()
}

/// Runs that watch the input mask and the shot flag as part of the state.
/// State 0: nothing held, no shot. State 1: `b` held, shot in flight.
fn input_run(id: &str) -> RunSpec {
    run(id)
        .watching("input", None, true)
        .watching("shot", Some(SHOT), true)
        .state(0, json!({"input": 0, "shot": 0}))
        .state(1, json!({"input": HELD_B, "shot": 1}))
}

/// A run that watches the death flag and the bomb count (timeline values).
fn death_run(id: &str, timeline: Vec<Value>) -> RunSpec {
    let mut spec = run(id)
        .watching("dead", Some(DEAD), true)
        .watching("bombs", Some(BOMBS), false)
        .state(0, json!({"dead": 0}))
        .state(1, json!({"dead": 1}));
    spec.timeline = timeline;
    spec
}

// ── Claims files: validation ─────────────────────────────────────────────────

fn claims_error(file: Value) -> ClaimsError {
    let w = World::new().claims(file);
    match w.claim_set(&w.config()) {
        Ok(_) => panic!("expected the claims file to be refused"),
        Err(e) => e,
    }
}

#[test]
fn a_claims_error_names_the_file_the_id_the_path_and_the_reason() {
    let e = claims_error(claims_file(
        vec![json!({"id": "survey.x", "origin": "rumour", "text": "t"})],
        vec![],
    ));
    let shown = e.to_string();
    assert!(
        shown.starts_with("claims.json: survey.x: $.claims[0].origin: "),
        "{shown}"
    );
    assert_eq!(e.id.as_deref(), Some("survey.x"));
}

#[test]
fn a_claim_id_must_match_the_fact_id_pattern() {
    for bad in ["Survey.X", "-x", "a b", ""] {
        let e = claims_error(claims_file(vec![claim_json(bad, "survey", "t")], vec![]));
        assert!(e.path.ends_with(".id"), "{bad:?}: {e}");
    }
}

#[test]
fn a_claim_id_may_not_equal_a_fact_id() {
    let e = claims_error(claims_file(
        vec![claim_json("var.dead", "survey", "t")],
        vec![],
    ));
    assert_eq!(e.path, "$.claims[0].id", "{e}");
}

#[test]
fn a_claim_origin_must_be_survey_external_owner_or_other() {
    for good in ["survey", "external", "owner", "other"] {
        let w = World::new().claims(claims_file(vec![claim_json("c.one", good, "t")], vec![]));
        assert!(w.claim_set(&w.config()).is_ok(), "{good}");
    }
    let e = claims_error(claims_file(
        vec![json!({"id": "c.one", "origin": "llm", "text": "t"})],
        vec![],
    ));
    assert_eq!(e.path, "$.claims[0].origin", "{e}");
}

#[test]
fn an_external_claim_needs_a_source() {
    let e = claims_error(claims_file(
        vec![json!({"id": "ext.x", "origin": "external", "text": "t"})],
        vec![],
    ));
    assert_eq!(e.path, "$.claims[0].source", "{e}");
}

#[test]
fn claim_text_is_one_to_three_hundred_characters() {
    let ok = "x".repeat(300);
    let w = World::new().claims(claims_file(
        vec![claim_json("c.one", "survey", &ok)],
        vec![],
    ));
    assert!(w.claim_set(&w.config()).is_ok());
    for bad in [String::new(), "x".repeat(301)] {
        let e = claims_error(claims_file(
            vec![claim_json("c.one", "survey", &bad)],
            vec![],
        ));
        assert_eq!(e.path, "$.claims[0].text", "{e}");
    }
}

#[test]
fn a_check_may_only_be_attached_to_a_current_fact() {
    let e = claims_error(claims_file(
        vec![],
        vec![
            json!({"fact": "var.ghost", "check": {"values_within": {"var": "var.dead", "max": 1}}}),
        ],
    ));
    assert_eq!(e.path, "$.checks[0].fact", "{e}");
    assert_eq!(e.id.as_deref(), Some("var.ghost"));
}

#[test]
fn a_check_naming_an_unknown_variable_is_refused() {
    let e = claims_error(claims_file(
        vec![with_check(
            claim_json("c.one", "survey", "t"),
            json!({"values_within": {"var": "var.ghost", "max": 1}}),
        )],
        vec![],
    ));
    assert!(e.to_string().contains("var.ghost"), "{e}");
    assert!(e.path.starts_with("$.claims[0].check"), "{e}");
}

#[test]
fn depends_on_must_name_variables() {
    let mut c = claim_json("c.one", "survey", "t");
    c["depends_on"] = json!(["var.ghost"]);
    let e = claims_error(claims_file(vec![c], vec![]));
    assert!(e.path.starts_with("$.claims[0].depends_on"), "{e}");
}

#[test]
fn a_check_naming_an_unknown_named_state_is_refused() {
    let e = claims_error(claims_file(
        vec![with_check(
            claim_json("c.one", "survey", "t"),
            json!({"executes_only_when": {"at": ["0x001000"], "when": {"state": "nonesuch"}}}),
        )],
        vec![],
    ));
    assert!(e.to_string().contains("nonesuch"), "{e}");
}

#[test]
fn an_about_entry_that_resolves_to_nothing_is_a_warning_and_the_claim_is_kept() {
    let mut c = claim_json("survey.lost", "survey", "Points at nothing known");
    c["about"] = json!(["0x007770", "0x001000"]);
    let s = World::new()
        .claims(claims_file(vec![c], vec![]))
        .snapshot(&[]);
    let c = claim(&s, "survey.lost");
    assert_eq!(c.unresolved_about, vec!["0x007770"]);
    assert_eq!(
        c.anchors,
        vec![entity(WEAPON)],
        "the resolvable entry still anchors"
    );
    assert!(
        s.warnings.iter().any(|w| w.contains("0x007770")),
        "{:?}",
        s.warnings
    );
    assert!(
        has_review(&s, "unanchored", "survey.lost"),
        "{:?}",
        s.review
    );
}

// ── Base statuses ────────────────────────────────────────────────────────────

#[test]
fn a_fact_without_observation_is_open_when_unknown_and_inferred_otherwise() {
    let mut w = World::new();
    w.facts = vec![
        fact_with("f.unknown", "rule", None, "unknown", json!({}), &[]),
        fact_with("f.inferred", "rule", None, "inferred", json!({}), &[]),
        fact_with("f.confirmed", "rule", None, "confirmed", json!({}), &[]),
    ];
    let s = w.snapshot(&[run("r1").executes(&[WEAPON], 10)]);
    assert_eq!(claim(&s, "f.unknown").status, Status::Open);
    assert_eq!(claim(&s, "f.inferred").status, Status::Inferred);
    assert_eq!(
        claim(&s, "f.confirmed").status,
        Status::Inferred,
        "confirmed in the facts is not the same as observed"
    );
}

#[test]
fn a_confirmed_fact_without_a_resolving_observation_is_a_review_item() {
    let mut w = World::new();
    w.facts = vec![
        fact_with("f.confirmed", "rule", None, "confirmed", json!({}), &[]),
        fact_with("f.inferred", "rule", None, "inferred", json!({}), &[]),
    ];
    let s = w.snapshot(&[]);
    let item = s
        .review
        .iter()
        .find(|r| r.kind == "confirmed-no-observation" && r.subject == "f.confirmed")
        .unwrap_or_else(|| panic!("{:?}", s.review));
    assert_eq!(
        item.detail,
        "confirmed in the facts, no resolving observation"
    );
    assert!(!has_review(&s, "confirmed-no-observation", "f.inferred"));
}

#[test]
fn a_confirmed_fact_with_a_supporting_check_is_verified_and_not_a_review_item() {
    let mut w = World::new();
    w.facts.push(fact_with(
        "routine.weapon",
        "routine",
        Some("weapons"),
        "confirmed",
        json!({"space": "rom", "address": "0x001000", "role": "fires"}),
        &[entity(WEAPON)],
    ));
    let w = w.claims(claims_file(
        vec![],
        vec![json!({"fact": "routine.weapon", "check": {"executes": {"at": ["0x001000"]}}})],
    ));
    let s = w.snapshot(&[run("r1").executes(&[WEAPON], 10)]);
    assert_eq!(claim(&s, "routine.weapon").status, Status::Verified);
    assert!(!has_review(
        &s,
        "confirmed-no-observation",
        "routine.weapon"
    ));
}

#[test]
fn a_confirmed_fact_that_is_contradicted_is_contradicted_and_not_a_review_item() {
    let mut w = World::new();
    w.facts.push(fact_with(
        "rule.shot-cap",
        "rule",
        Some("weapons"),
        "confirmed",
        json!({}),
        &[],
    ));
    let w = w.claims(claims_file(
        vec![],
        vec![json!({"fact": "rule.shot-cap", "check": {"values_within": {"var": "var.shot", "max": 0}}})],
    ));
    let mut spec = input_run("r1");
    spec.timeline = vec![
        seg(1, 9, 0, json!({"input": 0, "shot": 0})),
        seg(10, 19, 1, json!({"input": HELD_B, "shot": 1})),
    ];
    let s = w.snapshot(&[spec]);
    assert_eq!(claim(&s, "rule.shot-cap").status, Status::Contradicted);
    assert!(!has_review(&s, "confirmed-no-observation", "rule.shot-cap"));
}

#[test]
fn an_unknown_fact_with_a_supporting_observation_is_verified() {
    let mut w = World::new();
    w.facts
        .push(fact_with("rule.x", "rule", None, "unknown", json!({}), &[]));
    let w = w.claims(claims_file(
        vec![],
        vec![json!({"fact": "rule.x", "check": {"executes": {"at": ["0x002000"]}}})],
    ));
    let s = w.snapshot(&[run("r1").executes(&[ENEMY_FIRE], 10)]);
    assert_eq!(claim(&s, "rule.x").status, Status::Verified);
}

#[test]
fn survey_owner_and_other_claims_are_inferred_with_or_without_a_check() {
    let check = json!({"executes": {"at": ["0x003000"]}});
    let mut claims = vec![];
    for origin in ["survey", "owner", "other"] {
        claims.push(claim_json(&format!("{origin}.plain"), origin, "t"));
        claims.push(with_check(
            claim_json(&format!("{origin}.checked"), origin, "t"),
            check.clone(),
        ));
    }
    let s = World::new()
        .claims(claims_file(claims, vec![]))
        .snapshot(&[run("r1").executes(&[WEAPON], 10)]);
    for origin in ["survey", "owner", "other"] {
        assert_eq!(
            claim(&s, &format!("{origin}.plain")).status,
            Status::Inferred
        );
        assert_eq!(
            claim(&s, &format!("{origin}.checked")).status,
            Status::Inferred
        );
    }
}

#[test]
fn an_external_claim_is_open_without_a_check_and_inferred_with_one() {
    let s = World::new()
        .claims(claims_file(
            vec![
                claim_json("ext.plain", "external", "t"),
                with_check(
                    claim_json("ext.checked", "external", "t"),
                    json!({"executes": {"at": ["0x003000"]}}),
                ),
            ],
            vec![],
        ))
        .snapshot(&[run("r1").executes(&[WEAPON], 10)]);
    assert_eq!(claim(&s, "ext.plain").status, Status::Open);
    assert_eq!(claim(&s, "ext.checked").status, Status::Inferred);
    assert_eq!(
        claim(&s, "ext.plain").source.as_deref(),
        Some("instruction manual")
    );
}

#[test]
fn every_fact_and_every_claim_gets_exactly_one_status_and_is_listed_once() {
    let s = World::new()
        .claims(claims_file(
            vec![
                claim_json("survey.a", "survey", "t"),
                claim_json("ext.b", "external", "t"),
            ],
            vec![],
        ))
        .snapshot(&[]);
    let listed: BTreeSet<&str> = ids(&s).into_iter().collect();
    assert_eq!(listed.len(), s.claims.len(), "no id twice");
    for id in [
        "var.flow",
        "var.dead",
        "var.bombs",
        "var.shot",
        "var.lives",
        "survey.a",
        "ext.b",
    ] {
        assert!(listed.contains(id), "{id} missing from {listed:?}");
    }
    let mut sorted = ids(&s);
    sorted.sort();
    assert_eq!(ids(&s), sorted, "claims are sorted by id");
}

// ── executes ─────────────────────────────────────────────────────────────────

#[test]
fn executes_is_supported_by_a_run_that_executed_an_at_address_with_a_full_record() {
    let w = World::new().claims(claims_file(
        vec![with_check(
            claim_json("survey.fires", "survey", "Enemies fire"),
            json!({"executes": {"at": ["0x002000"]}}),
        )],
        vec![],
    ));
    let b = w.build(&[run("r1").executes(&[ENEMY_FIRE], 1200)]);
    let c = claim(&b.snapshot, "survey.fires");
    assert_eq!(c.status, Status::Verified);
    assert_eq!(c.supporting_runs, 1);
    let rec = &counted(c, Effect::Supports)[0];
    assert_eq!(rec.run, "r1");
    assert_eq!((rec.first, rec.last), (1200, 1202));
    assert_eq!(rec.file, "coverage.jsonl");
    assert_eq!(rec.sha256, b.sha256("r1", "coverage.jsonl"));
    assert!(!rec.perturbed);
    assert!(
        rec.detail.contains("executed at 0x002000"),
        "{}",
        rec.detail
    );
    assert!(rec.detail.contains("1200"), "{}", rec.detail);
}

#[test]
fn executes_never_contradicts_and_absence_is_not_a_contradiction() {
    let w = World::new().claims(claims_file(
        vec![with_check(
            claim_json("survey.bombs", "survey", "Bombs go off"),
            json!({"executes": {"at": ["0x003000"]}}),
        )],
        vec![],
    ));
    let s = w.snapshot(&[run("r1").executes(&[WEAPON, ENEMY_FIRE], 10)]);
    let c = claim(&s, "survey.bombs");
    assert_eq!(c.status, Status::Inferred);
    assert!(c.evidence.is_empty(), "{:?}", c.evidence);
    assert!(
        has_review(&s, "no-observation", "survey.bombs"),
        "{:?}",
        s.review
    );
}

#[test]
fn executes_when_counts_only_executions_in_states_where_the_condition_holds() {
    let w = World::new().claims(claims_file(
        vec![with_check(
            claim_json("survey.b-fires", "survey", "Fires while b is held"),
            json!({"executes": {"at": ["0x002000"], "when": {"var": "input", "held": "b"}}}),
        )],
        vec![],
    ));
    let outside = w.snapshot(&[input_run("r1").executes_in(0, &[ENEMY_FIRE], 10)]);
    let c = claim(&outside, "survey.b-fires");
    assert_eq!(
        c.status,
        Status::Inferred,
        "executing without b neither supports nor contradicts"
    );
    assert!(counted(c, Effect::Contradicts).is_empty());

    let inside = w.snapshot(&[input_run("r1").executes_in(1, &[ENEMY_FIRE], 10)]);
    assert_eq!(claim(&inside, "survey.b-fires").status, Status::Verified);
}

#[test]
fn executes_with_a_condition_is_not_evaluable_in_a_run_that_does_not_watch_its_variable() {
    let w = World::new().claims(claims_file(
        vec![with_check(
            claim_json("survey.b-fires", "survey", "Fires while b is held"),
            json!({"executes": {"at": ["0x002000"], "when": {"var": "input", "held": "b"}}}),
        )],
        vec![],
    ));
    let s = w.snapshot(&[run("blind").executes(&[ENEMY_FIRE], 10)]);
    let c = claim(&s, "survey.b-fires");
    assert_eq!(c.status, Status::Inferred);
    assert_eq!(c.not_evaluable.len(), 1);
    assert_eq!(c.not_evaluable[0].run, "blind");
    assert!(
        c.not_evaluable[0].reason.contains("input"),
        "{:?}",
        c.not_evaluable
    );
    assert!(
        has_review(&s, "not-evaluable", "survey.b-fires"),
        "{:?}",
        s.review
    );
}

// ── executes_only_when ───────────────────────────────────────────────────────

fn only_with_b() -> World {
    World::new().claims(claims_file(
        vec![with_check(
            claim_json("survey.bomb-needs-b", "survey", "The bomb routine runs only while b is held"),
            json!({"executes_only_when": {"at": ["0x003000"], "when": {"var": "input", "held": "b"}}}),
        )],
        vec![],
    ))
}

#[test]
fn executes_only_when_is_contradicted_by_an_execution_where_the_condition_is_false() {
    let s = only_with_b().snapshot(&[input_run("r1").executes_in(0, &[BOMB], 1200)]);
    let c = claim(&s, "survey.bomb-needs-b");
    assert_eq!(c.status, Status::Contradicted);
    let rec = &counted(c, Effect::Contradicts)[0];
    assert_eq!(rec.run, "r1");
    assert_eq!(rec.file, "coverage.jsonl");
    assert!(
        rec.detail.contains("executed at 0x003000"),
        "{}",
        rec.detail
    );
    assert!(
        rec.detail.contains("input:0"),
        "the state is shown: {}",
        rec.detail
    );
}

#[test]
fn executes_only_when_is_supported_when_every_execution_satisfied_the_condition() {
    let s = only_with_b().snapshot(&[input_run("r1").executes_in(1, &[BOMB], 1200)]);
    assert_eq!(claim(&s, "survey.bomb-needs-b").status, Status::Verified);
}

#[test]
fn one_execution_outside_the_condition_contradicts_even_alongside_supporting_ones() {
    let s = only_with_b().snapshot(&[
        input_run("r1").executes_in(1, &[BOMB], 100),
        input_run("r2")
            .executes_in(1, &[BOMB], 100)
            .executes_in(0, &[BOMB], 500),
    ]);
    let c = claim(&s, "survey.bomb-needs-b");
    assert_eq!(c.status, Status::Contradicted);
    assert!(
        c.evidence
            .first()
            .is_some_and(|e| e.effect == Effect::Contradicts),
        "contradicting observations are listed first: {:?}",
        c.evidence
    );
}

#[test]
fn executes_only_when_is_not_evaluable_without_the_variable_in_the_state() {
    let s = only_with_b().snapshot(&[
        run("blind").executes(&[BOMB], 10),
        run("outside-state")
            .watching("input", None, false)
            .executes(&[BOMB], 10),
    ]);
    let c = claim(&s, "survey.bomb-needs-b");
    assert_eq!(c.status, Status::Inferred, "nothing could judge it");
    let runs: Vec<&str> = c.not_evaluable.iter().map(|n| n.run.as_str()).collect();
    assert_eq!(runs, vec!["blind", "outside-state"]);
    assert!(has_review(&s, "not-evaluable", "survey.bomb-needs-b"));
}

fn play_world(when: Value) -> World {
    let mut w = World::new().claims(claims_file(
        vec![with_check(
            claim_json(
                "survey.weapon-in-play",
                "survey",
                "The weapon runs only in play",
            ),
            json!({"executes_only_when": {"at": ["0x001000"], "when": when}}),
        )],
        vec![],
    ));
    w.config = json!({"format": 1, "player_facing_topics": ["weapons"],
        "states": [{"name": "play", "when": {"var": "var.flow", "eq": 4}}]});
    w
}

fn flow_run(id: &str) -> RunSpec {
    run(id)
        .watching("flow", Some(FLOW), true)
        .state(0, json!({"flow": 2}))
        .state(1, json!({"flow": 4}))
}

#[test]
fn executes_only_when_accepts_a_named_state_leaf() {
    let w = play_world(json!({"state": "play"}));
    let ok = w.snapshot(&[flow_run("r1").executes_in(1, &[WEAPON], 10)]);
    let c = claim(&ok, "survey.weapon-in-play");
    assert_eq!(c.status, Status::Verified);
    assert!(
        counted(c, Effect::Supports)[0]
            .states
            .contains(&"play".to_string())
    );
    assert_eq!(c.supporting_states, vec!["play"]);

    let bad = w.snapshot(&[flow_run("r1").executes_in(0, &[WEAPON], 10)]);
    assert_eq!(
        claim(&bad, "survey.weapon-in-play").status,
        Status::Contradicted
    );
}

#[test]
fn a_named_state_leaf_needs_the_states_variables_in_the_run_state() {
    let w = play_world(json!({"all": [{"state": "play"}, {"not": {"var": "input", "held": "b"}}]}));
    // Watches the flow but not the input: cannot evaluate the composite.
    let s = w.snapshot(&[flow_run("r1").executes_in(1, &[WEAPON], 10)]);
    let c = claim(&s, "survey.weapon-in-play");
    assert_eq!(c.status, Status::Inferred);
    assert_eq!(c.not_evaluable.len(), 1, "{:?}", c.not_evaluable);
}

// ── value_unchanged_across / value_after ─────────────────────────────────────

fn bombs_kept() -> World {
    World::new().claims(claims_file(
        vec![with_check(
            claim_json(
                "survey.bombs-kept",
                "survey",
                "Dying does not change the bomb count",
            ),
            json!({"value_unchanged_across": {"var": "var.bombs",
                   "transition": {"var": "var.dead", "from": 1, "to": 0}}}),
        )],
        vec![],
    ))
}

#[test]
fn value_unchanged_across_is_supported_when_the_value_is_equal_across_the_boundary() {
    let b = bombs_kept().build(&[death_run(
        "r1",
        vec![
            seg(1, 99, 0, json!({"dead": 0, "bombs": 2})),
            seg(100, 199, 1, json!({"dead": 1, "bombs": 2})),
            seg(200, 299, 0, json!({"dead": 0, "bombs": 2})),
        ],
    )]);
    let c = claim(&b.snapshot, "survey.bombs-kept");
    assert_eq!(c.status, Status::Verified);
    let rec = &counted(c, Effect::Supports)[0];
    assert_eq!(rec.file, "timeline.jsonl");
    assert_eq!(rec.sha256, b.sha256("r1", "timeline.jsonl"));
}

#[test]
fn value_unchanged_across_is_contradicted_when_the_value_changes_in_the_segment_of_the_transition()
{
    let s = bombs_kept().snapshot(&[death_run(
        "r1",
        vec![
            seg(1, 99, 0, json!({"dead": 0, "bombs": 2})),
            seg(100, 199, 1, json!({"dead": 1, "bombs": 2})),
            seg(200, 299, 0, json!({"dead": 0, "bombs": 3})),
        ],
    )]);
    let c = claim(&s, "survey.bombs-kept");
    assert_eq!(c.status, Status::Contradicted);
    let rec = &counted(c, Effect::Contradicts)[0];
    assert!(rec.detail.contains("var.bombs"), "{}", rec.detail);
    assert!(
        rec.detail.contains("200"),
        "names the frame of the boundary: {}",
        rec.detail
    );
}

#[test]
fn a_change_in_a_later_segment_is_not_a_change_across_the_transition() {
    let s = bombs_kept().snapshot(&[death_run(
        "r1",
        vec![
            seg(100, 199, 1, json!({"dead": 1, "bombs": 2})),
            seg(200, 299, 0, json!({"dead": 0, "bombs": 2})),
            seg(300, 399, 0, json!({"dead": 0, "bombs": 1})),
        ],
    )]);
    assert_eq!(claim(&s, "survey.bombs-kept").status, Status::Verified);
}

#[test]
fn a_transition_value_in_the_first_segment_has_no_boundary_and_is_not_observed() {
    let s = bombs_kept().snapshot(&[death_run(
        "r1",
        vec![
            seg(1, 99, 0, json!({"dead": 0, "bombs": 5})),
            seg(100, 199, 0, json!({"dead": 0, "bombs": 4})),
        ],
    )]);
    let c = claim(&s, "survey.bombs-kept");
    assert_eq!(c.status, Status::Inferred);
    assert!(c.evidence.is_empty(), "{:?}", c.evidence);
}

#[test]
fn value_checks_read_the_timeline_so_the_variable_need_not_be_part_of_the_state() {
    // `bombs` is watched with `state: false` in `death_run`; it still counts.
    let s = bombs_kept().snapshot(&[death_run(
        "r1",
        vec![
            seg(100, 199, 1, json!({"dead": 1, "bombs": 2})),
            seg(200, 299, 0, json!({"dead": 0, "bombs": 2})),
        ],
    )]);
    assert!(claim(&s, "survey.bombs-kept").not_evaluable.is_empty());
}

#[test]
fn value_unchanged_across_is_not_evaluable_in_a_run_that_does_not_watch_the_variable() {
    let mut spec = run("r1")
        .watching("dead", Some(DEAD), true)
        .state(0, json!({"dead": 0}))
        .state(1, json!({"dead": 1}));
    spec.timeline = vec![
        seg(100, 199, 1, json!({"dead": 1})),
        seg(200, 299, 0, json!({"dead": 0})),
    ];
    let s = bombs_kept().snapshot(&[spec]);
    let c = claim(&s, "survey.bombs-kept");
    assert_eq!(c.status, Status::Inferred);
    assert_eq!(c.not_evaluable.len(), 1);
    assert!(
        c.not_evaluable[0].reason.contains("var.bombs"),
        "{:?}",
        c.not_evaluable
    );
}

fn bombs_reset_to(equals: i64) -> World {
    World::new().claims(claims_file(
        vec![with_check(
            claim_json("survey.bombs-reset", "survey", "Bombs reset on respawn"),
            json!({"value_after": {"var": "var.bombs",
                   "transition": {"var": "var.dead", "from": 1, "to": 0}, "equals": equals}}),
        )],
        vec![],
    ))
}

fn respawn_with(bombs_after: i64) -> RunSpec {
    death_run(
        "r1",
        vec![
            seg(1, 99, 0, json!({"dead": 0, "bombs": 1})),
            seg(100, 199, 1, json!({"dead": 1, "bombs": 1})),
            seg(200, 299, 0, json!({"dead": 0, "bombs": bombs_after})),
        ],
    )
}

#[test]
fn value_after_is_supported_when_the_value_at_the_transition_equals_the_claim() {
    let s = bombs_reset_to(3).snapshot(&[respawn_with(3)]);
    assert_eq!(claim(&s, "survey.bombs-reset").status, Status::Verified);
}

#[test]
fn value_after_is_contradicted_when_the_value_at_the_transition_differs() {
    let s = bombs_reset_to(3).snapshot(&[respawn_with(2)]);
    let c = claim(&s, "survey.bombs-reset");
    assert_eq!(c.status, Status::Contradicted);
    assert_eq!(counted(c, Effect::Contradicts)[0].file, "timeline.jsonl");
}

#[test]
fn value_after_without_the_transition_in_any_run_keeps_its_base_status() {
    let s = bombs_reset_to(3).snapshot(&[death_run(
        "r1",
        vec![seg(1, 99, 0, json!({"dead": 0, "bombs": 1}))],
    )]);
    assert_eq!(claim(&s, "survey.bombs-reset").status, Status::Inferred);
}

#[test]
fn a_fact_check_from_the_claims_file_applies_to_the_fact() {
    let w = World::new().claims(claims_file(
        vec![],
        vec![json!({"fact": "var.bombs",
                    "check": {"value_after": {"var": "var.bombs",
                              "transition": {"var": "var.dead", "from": 1, "to": 0}, "equals": 3}},
                    "depends_on": ["var.dead"]})],
    ));
    let s = w.snapshot(&[respawn_with(3)]);
    let c = claim(&s, "var.bombs");
    assert_eq!(c.origin, "fact");
    assert_eq!(c.status, Status::Verified);
    assert_eq!(c.file.as_deref(), Some("claims.json"));
}

// ── values_within ────────────────────────────────────────────────────────────

fn shot_within(check: Value) -> World {
    World::new().claims(claims_file(
        vec![with_check(
            claim_json("survey.shot-flag", "survey", "The shot flag is 0 or 1"),
            json!({"values_within": check}),
        )],
        vec![],
    ))
}

fn shot_values(values: &[i64]) -> RunSpec {
    let mut spec = run("r1").watching("shot", Some(SHOT), false);
    spec.timeline = values
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let first = 1 + i as u64 * 100;
            seg(first, first + 99, 0, json!({"shot": v}))
        })
        .collect();
    spec
}

#[test]
fn values_within_is_supported_when_every_observed_value_is_inside() {
    for check in [
        json!({"var": "var.shot", "in": [0, 1]}),
        json!({"var": "var.shot", "min": 0, "max": 1}),
    ] {
        let s = shot_within(check.clone()).snapshot(&[shot_values(&[0, 1, 0])]);
        assert_eq!(
            claim(&s, "survey.shot-flag").status,
            Status::Verified,
            "{check}"
        );
    }
}

#[test]
fn values_within_is_contradicted_by_any_observed_value_outside() {
    for check in [
        json!({"var": "var.shot", "in": [0, 1]}),
        json!({"var": "var.shot", "max": 1}),
        json!({"var": "var.shot", "min": 0}),
    ] {
        let s = shot_within(check.clone()).snapshot(&[shot_values(&[0, 1, -1, 2])]);
        let c = claim(&s, "survey.shot-flag");
        assert_eq!(c.status, Status::Contradicted, "{check}");
        assert!(
            counted(c, Effect::Contradicts)[0]
                .detail
                .contains("var.shot")
        );
    }
}

#[test]
fn values_within_is_not_evaluable_in_a_run_that_does_not_watch_the_variable() {
    let s = shot_within(json!({"var": "var.shot", "max": 1}))
        .snapshot(&[run("blind").executes(&[WEAPON], 10)]);
    let c = claim(&s, "survey.shot-flag");
    assert_eq!(c.status, Status::Inferred);
    assert_eq!(c.not_evaluable[0].run, "blind");
    assert!(has_review(&s, "not-evaluable", "survey.shot-flag"));
}

// ── table_count ──────────────────────────────────────────────────────────────

/// Dispatches from `enemy_fire` through the jump table to the given indices.
fn dispatching(id: &str, indices: &[u64]) -> RunSpec {
    let mut spec = run(id).executes(&[ENEMY_FIRE], 10);
    for (n, i) in indices.iter().enumerate() {
        spec = spec.edge(0x2004, 0x5000 + i * 0x10, 100 + n as u64);
    }
    spec
}

fn jump_table_fact(data: Value) -> FactInput {
    fact_with(
        "table.jump",
        "table",
        Some("weapons"),
        "inferred",
        data,
        &[format!("{CORP}:tbl_9000")],
    )
}

fn table_count(count: u64) -> World {
    World::new().claims(claims_file(
        vec![with_check(
            claim_json(
                "survey.jump-count",
                "survey",
                "The jump table has N entries",
            ),
            json!({"table_count": {"table": "0x009000", "count": count}}),
        )],
        vec![],
    ))
}

#[test]
fn a_dispatch_beyond_the_claimed_count_is_a_review_item_never_a_contradiction() {
    // Reader edges can be direct calls rather than dispatches, so they alone
    // never contradict a count: the claim keeps its base status.
    let s = table_count(3).snapshot(&[dispatching("r1", &[0, 3])]);
    let c = claim(&s, "survey.jump-count");
    assert_eq!(c.status, Status::Inferred);
    assert_eq!(c.status, c.base);
    assert!(
        counted(c, Effect::Contradicts).is_empty(),
        "{:?}",
        c.evidence
    );
    assert!(
        !c.evidence.iter().any(|e| e.effect == Effect::Contradicts),
        "{:?}",
        c.evidence
    );
    assert!(
        has_review(&s, "table-count-above", "survey.jump-count"),
        "{:?}",
        s.review
    );
}

#[test]
fn a_reader_edge_to_the_last_index_alone_does_not_verify_the_count() {
    // A reader's edge to the last index looks the same as a direct call.
    let s = table_count(4).snapshot(&[dispatching("r1", &[1, 3])]);
    let c = claim(&s, "survey.jump-count");
    assert_ne!(c.status, Status::Verified, "{:?}", c.evidence);
    assert_eq!(c.status, c.base);
    assert!(counted(c, Effect::Supports).is_empty(), "{:?}", c.evidence);
    assert!(counted(c, Effect::Contradicts).is_empty());
    assert!(
        has_review(&s, "table-count-last-index", "survey.jump-count"),
        "{:?}",
        s.review
    );
}

#[test]
fn a_count_with_no_dispatch_at_the_last_index_raises_no_last_index_item() {
    let s = table_count(4).snapshot(&[dispatching("r1", &[0, 1])]);
    assert!(
        !s.review.iter().any(|r| r.kind == "table-count-last-index"),
        "{:?}",
        s.review
    );
}

#[test]
fn table_count_below_the_claim_is_a_review_item_not_a_contradiction() {
    let s = table_count(4).snapshot(&[dispatching("r1", &[0, 1])]);
    let c = claim(&s, "survey.jump-count");
    assert_eq!(c.status, Status::Inferred);
    assert!(counted(c, Effect::Contradicts).is_empty());
    let item = s
        .review
        .iter()
        .find(|r| r.kind == "table-count-below" && r.subject == "survey.jump-count")
        .unwrap_or_else(|| panic!("{:?}", s.review));
    assert_eq!(
        item.detail,
        "highest observed index 1 of claimed count 4; not a contradiction"
    );
}

#[test]
fn table_count_may_name_the_table_by_its_fact() {
    let mut w = World::new();
    w.facts.push(jump_table_fact(
        json!({"space": "rom", "address": "0x009000", "stride": 4}),
    ));
    let w = w.claims(claims_file(
        vec![with_check(
            claim_json("survey.jump-count", "survey", "t"),
            json!({"table_count": {"table": "table.jump", "count": 4}}),
        )],
        vec![],
    ));
    let s = w.snapshot(&[dispatching("r1", &[3])]);
    // The check resolves the table by its fact (it is evaluated, with the
    // last-index review item), and a last-index reader edge does not verify.
    assert_eq!(claim(&s, "survey.jump-count").status, Status::Inferred);
    assert!(
        has_review(&s, "table-count-last-index", "survey.jump-count"),
        "{:?}",
        s.review
    );
}

#[test]
fn a_code_table_fact_with_a_count_is_checked_automatically() {
    let mut w = World::new();
    w.facts.push(jump_table_fact(
        json!({"space": "rom", "address": "0x009000",
        "stride": 4, "count": 3, "code": {"kind": "code-pointers"}}),
    ));
    let s = w.snapshot(&[dispatching("r1", &[3])]);
    let c = claim(&s, "table.jump");
    assert!(c.check_auto, "applied automatically");
    assert!(c.check.is_some());
    assert_eq!(
        c.status,
        Status::Inferred,
        "index 3 is beyond a count of 3, from reader edges only: a review item"
    );
    assert!(
        s.review
            .iter()
            .any(|r| r.kind == "table-count-above" && r.subject == "table.jump"),
        "{:?}",
        s.review
    );
}

#[test]
fn a_table_fact_without_a_code_object_gets_no_automatic_check() {
    let mut w = World::new();
    w.facts.push(jump_table_fact(
        json!({"space": "rom", "address": "0x009000", "stride": 4, "count": 3}),
    ));
    let s = w.snapshot(&[dispatching("r1", &[3])]);
    let c = claim(&s, "table.jump");
    assert!(!c.check_auto);
    assert!(c.check.is_none());
    assert_eq!(c.status, Status::Inferred);
}

#[test]
fn an_explicit_check_on_a_code_table_fact_replaces_the_automatic_one() {
    let mut w = World::new();
    w.facts.push(jump_table_fact(
        json!({"space": "rom", "address": "0x009000",
        "stride": 4, "count": 3, "code": {"kind": "code-pointers"}}),
    ));
    let w = w.claims(claims_file(
        vec![],
        vec![json!({"fact": "table.jump",
                    "check": {"table_count": {"table": "table.jump", "count": 4}}})],
    ));
    let s = w.snapshot(&[dispatching("r1", &[3])]);
    let c = claim(&s, "table.jump");
    assert!(!c.check_auto);
    // Explicit check (count 4) evaluated: index 3 is the last index, which
    // does not verify; the automatic check (count 3) would have said "above".
    assert_eq!(c.status, Status::Inferred);
    assert!(
        has_review(&s, "table-count-last-index", "table.jump"),
        "{:?}",
        s.review
    );
    assert!(
        !has_review(&s, "table-count-above", "table.jump"),
        "{:?}",
        s.review
    );
}

// ── Perturbation ─────────────────────────────────────────────────────────────

/// "Enemies fire aimed shots", checked by the enemy-fire routine executing;
/// the claim depends on the death flag (an invincible run would skew it).
fn aimed_shots() -> World {
    let mut aimed = with_check(
        claim_json("survey.aimed-shots", "survey", "enemies fire aimed shots"),
        json!({"executes": {"at": ["0x002000"]}}),
    );
    aimed["depends_on"] = json!(["var.dead"]);
    let weapon = with_check(
        claim_json("survey.weapon-runs", "survey", "the weapon routine runs"),
        json!({"executes": {"at": ["0x001000"]}}),
    );
    World::new().claims(claims_file(vec![aimed, weapon], vec![]))
}

/// Run P: invincible (pokes the death flag) and executes both routines.
fn invincible(id: &str) -> RunSpec {
    poke(run(id).executes(&[WEAPON, ENEMY_FIRE], 10), DEAD, &[])
}

#[test]
fn a_run_poked_on_a_variable_the_claim_depends_on_is_shown_but_not_counted() {
    let s = aimed_shots().snapshot(&[invincible("p")]);
    let c = claim(&s, "survey.aimed-shots");
    assert_eq!(
        c.status,
        Status::Inferred,
        "a perturbed observation never verifies"
    );
    assert_eq!(c.perturbed_runs, vec!["p"]);
    assert_eq!(c.evidence.len(), 1, "{:?}", c.evidence);
    assert!(c.evidence[0].perturbed);
    assert_eq!(c.evidence[0].effect, Effect::Supports);
    assert_eq!(c.supporting_runs, 0);
    assert!(
        has_review(&s, "perturbed-only", "survey.aimed-shots"),
        "{:?}",
        s.review
    );
}

#[test]
fn an_unpoked_run_verifies_the_same_claim() {
    let s = aimed_shots().snapshot(&[run("q").executes(&[ENEMY_FIRE], 10)]);
    let c = claim(&s, "survey.aimed-shots");
    assert_eq!(c.status, Status::Verified);
    assert!(c.perturbed_runs.is_empty());
}

#[test]
fn with_both_runs_the_claim_is_verified_by_the_unpoked_one_and_lists_the_poked_one() {
    let s = aimed_shots().snapshot(&[invincible("p"), run("q").executes(&[ENEMY_FIRE], 10)]);
    let c = claim(&s, "survey.aimed-shots");
    assert_eq!(c.status, Status::Verified);
    assert_eq!(c.supporting_runs, 1);
    assert_eq!(c.perturbed_runs, vec!["p"]);
    assert!(!has_review(&s, "perturbed-only", "survey.aimed-shots"));
}

#[test]
fn a_claim_that_does_not_depend_on_the_poked_variable_is_verified_by_the_poked_run() {
    let s = aimed_shots().snapshot(&[invincible("p")]);
    let c = claim(&s, "survey.weapon-runs");
    assert_eq!(c.status, Status::Verified);
    assert!(c.perturbed_runs.is_empty());
}

#[test]
fn a_poke_that_names_the_variable_perturbs_whatever_its_address() {
    let p = poke(
        run("p").executes(&[ENEMY_FIRE], 10),
        0xff_0f00,
        &["var.dead"],
    );
    let s = aimed_shots().snapshot(&[p]);
    assert_eq!(claim(&s, "survey.aimed-shots").status, Status::Inferred);
    assert_eq!(claim(&s, "survey.aimed-shots").perturbed_runs, vec!["p"]);
}

#[test]
fn a_poke_address_is_compared_after_the_address_mask() {
    let mut w = aimed_shots();
    w.mask = Some(0xff_ffff);
    let p = poke(
        run("p").executes(&[ENEMY_FIRE], 10),
        0xff00_0000 | DEAD,
        &[],
    );
    let s = w.snapshot(&[p]);
    assert_eq!(claim(&s, "survey.aimed-shots").status, Status::Inferred);
}

#[test]
fn a_poke_elsewhere_does_not_perturb() {
    let p = poke(run("p").executes(&[ENEMY_FIRE], 10), LIVES, &["var.lives"]);
    let s = aimed_shots().snapshot(&[p]);
    assert_eq!(claim(&s, "survey.aimed-shots").status, Status::Verified);
}

#[test]
fn the_checks_own_variables_count_as_dependencies() {
    // No `depends_on`: the condition reads the input mask, and the poke names it.
    let w = only_with_b();
    let p = poke(
        input_run("p").executes_in(0, &[BOMB], 10),
        0xff_0f00,
        &["input"],
    );
    let s = w.snapshot(&[p]);
    let c = claim(&s, "survey.bomb-needs-b");
    assert_eq!(
        c.status,
        Status::Inferred,
        "a perturbed contradiction is not counted"
    );
    assert_eq!(c.evidence[0].effect, Effect::Contradicts);
    assert!(c.evidence[0].perturbed);
}

// ── A survey's bets ──────────────────────────────────────────────────────────

/// Five survey claims; one run that watches the input mask, the shot flag,
/// the death flag and the bomb count, and dispatches through the big table.
fn survey_bets() -> (World, RunSpec) {
    let claims = vec![
        with_check(
            claim_json(
                "survey.bomb-needs-b",
                "survey",
                "The bomb routine runs only while b is held",
            ),
            json!({"executes_only_when": {"at": ["0x003000"], "when": {"var": "input", "held": "b"}}}),
        ),
        with_check(
            claim_json(
                "survey.fire-needs-shot",
                "survey",
                "Enemy fire runs only while a shot is out",
            ),
            json!({"executes_only_when": {"at": ["0x002000"], "when": {"var": "var.shot", "ne": 0}}}),
        ),
        with_check(
            claim_json("survey.bombs-kept", "survey", "Dying keeps the bomb count"),
            json!({"value_unchanged_across": {"var": "var.bombs",
                   "transition": {"var": "var.dead", "from": 1, "to": 0}}}),
        ),
        with_check(
            claim_json("survey.lives-cap", "survey", "Lives never exceed nine"),
            json!({"values_within": {"var": "var.lives", "max": 9}}),
        ),
        with_check(
            claim_json(
                "survey.big-table",
                "survey",
                "The bomb dispatch table has 92 entries",
            ),
            json!({"table_count": {"table": "0x00a000", "count": 92}}),
        ),
    ];
    let mut spec = run("s1")
        .watching("input", None, true)
        .watching("shot", Some(SHOT), true)
        .watching("dead", Some(DEAD), true)
        .watching("bombs", Some(BOMBS), false)
        .state(0, json!({"input": 0, "shot": 0, "dead": 0}))
        .state(1, json!({"input": 0, "shot": 0, "dead": 1}))
        .executes_in(0, &[BOMB], 1200)
        .executes_in(0, &[ENEMY_FIRE], 1500);
    spec.timeline = vec![
        seg(
            1,
            999,
            0,
            json!({"input": 0, "shot": 0, "dead": 0, "bombs": 1}),
        ),
        seg(
            1000,
            1099,
            1,
            json!({"input": 0, "shot": 0, "dead": 1, "bombs": 1}),
        ),
        seg(
            1100,
            3000,
            0,
            json!({"input": 0, "shot": 0, "dead": 0, "bombs": 3}),
        ),
    ];
    for (n, i) in [0u64, 12, 59].iter().enumerate() {
        spec = spec.edge(0x3004, 0x6000 + i * 0x10, 1300 + n as u64);
    }
    (World::new().claims(claims_file(claims, vec![])), spec)
}

#[test]
fn the_survey_bets_resolve_to_three_contradictions_one_untestable_and_one_review() {
    let (w, spec) = survey_bets();
    let s = w.snapshot(&[spec]);
    for id in [
        "survey.bomb-needs-b",
        "survey.fire-needs-shot",
        "survey.bombs-kept",
    ] {
        assert_eq!(claim(&s, id).status, Status::Contradicted, "{id}");
    }
    let lives = claim(&s, "survey.lives-cap");
    assert_eq!(lives.status, Status::Inferred);
    assert!(
        has_review(&s, "not-evaluable", "survey.lives-cap"),
        "{:?}",
        s.review
    );

    let table = claim(&s, "survey.big-table");
    assert_eq!(table.status, Status::Inferred);
    let item = s
        .review
        .iter()
        .find(|r| r.kind == "table-count-below" && r.subject == "survey.big-table")
        .unwrap_or_else(|| panic!("{:?}", s.review));
    assert_eq!(
        item.detail,
        "highest observed index 59 of claimed count 92; not a contradiction"
    );
}

#[test]
fn the_report_lists_exactly_the_contradicted_claims_each_with_its_observation() {
    let (w, spec) = survey_bets();
    let s = w.snapshot(&[spec]);
    let contradicted: Vec<&ClaimEntry> = s
        .claims
        .iter()
        .filter(|c| c.status == Status::Contradicted)
        .collect();
    assert_eq!(contradicted.len(), 3);

    let text = report::report_text(&s, None, None);
    let at = text
        .find("contradicted claims: 3")
        .unwrap_or_else(|| panic!("{text}"));
    let section = &text[at..];
    for c in &contradicted {
        assert!(section.contains(&c.id), "{} missing:\n{text}", c.id);
        let detail = &counted(c, Effect::Contradicts)[0].detail;
        assert!(
            section.contains(detail.as_str()),
            "{detail:?} missing:\n{text}"
        );
    }

    let json = report::report_json(&s, None, None);
    let listed = json["contradicted_claims"]
        .as_array()
        .unwrap_or_else(|| panic!("{json}"));
    assert_eq!(listed.len(), 3, "{json}");
    for c in &contradicted {
        let item = listed
            .iter()
            .find(|i| i.to_string().contains(&format!("\"{}\"", c.id)))
            .unwrap_or_else(|| panic!("{} missing from {json}", c.id));
        let detail = &counted(c, Effect::Contradicts)[0].detail;
        assert!(item.to_string().contains(detail.as_str()), "{item}");
    }
    assert_eq!(json["claims"]["contradicted"]["count"], 3);
    assert_eq!(
        json["claims"]["contradicted"]["expand"],
        "claims.contradicted"
    );
}

// ── Reasons for unreached code ───────────────────────────────────────────────

/// The weapon routine is player-facing (a routine fact with topic weapons);
/// its third block 0x1014 is not reached by `reaches_two`.
fn reasons_world(reasons: Value) -> World {
    let mut w = World::new();
    w.facts.push(fact_with(
        "routine.weapon",
        "routine",
        Some("weapons"),
        "inferred",
        json!({"space": "rom", "address": "0x001000", "role": "fires"}),
        &[entity(WEAPON)],
    ));
    w.reasons = Some(reasons);
    w
}

fn reasons(items: Vec<Value>) -> Value {
    json!({"format": 1, "reasons": items})
}

fn reason(target: &str, kind: &str, basis: &str, why: &str) -> Value {
    json!({"target": target, "kind": kind, "basis": basis, "reason": why, "by": "owner",
           "evidence": "capture notes"})
}

fn reaches_two() -> RunSpec {
    run("r1").executes(&[0x1000, 0x100a], 10)
}

fn line_with<'a>(text: &'a str, needle: &str) -> Vec<&'a str> {
    text.lines().filter(|l| l.contains(needle)).collect()
}

/// The player-facing sub-list (`needs a reason` or `reason given`) a line
/// containing `needle` falls under: the line itself when it starts with one,
/// else the nearest such heading above it (a blank line ends a list).
fn listed_under(text: &str, needle: &str) -> Option<&'static str> {
    let mut current: Option<&'static str> = None;
    for line in text.lines() {
        let t = line.trim_start();
        if line.trim().is_empty() {
            current = None;
        } else if t.starts_with("needs a reason") {
            current = Some("needs a reason");
        } else if t.starts_with("reason given") {
            current = Some("reason given");
        }
        if line.contains(needle) {
            return current;
        }
    }
    None
}

/// A count in the JSON report: a bare number or `{"count": N, ...}`.
fn count_of(v: &Value) -> u64 {
    v.as_u64()
        .or_else(|| v["count"].as_u64())
        .unwrap_or_else(|| panic!("not a count: {v}"))
}

#[test]
fn a_player_facing_static_only_block_without_a_reason_needs_one() {
    let s = reasons_world(reasons(vec![])).snapshot(&[reaches_two()]);
    let text = report::report_text(&s, None, None);
    assert_eq!(
        listed_under(&text, "0x001014-0x00101f"),
        Some("needs a reason"),
        "{text}"
    );
    let json = report::report_json(&s, None, None);
    assert!(
        json["player_facing_static_only"]["needs_reason"]
            .to_string()
            .contains("0x001014"),
        "{json}"
    );
    let v = expand(&s, "blocks.needs-reason", &ExpandOptions::default());
    assert_eq!(item_ids(&v, "start"), vec!["0x001014"]);
}

#[test]
fn a_waiver_moves_a_player_facing_block_to_reason_given() {
    let s = reasons_world(reasons(vec![reason(
        "0x001014",
        "block",
        "waiver",
        "debug path kept on purpose",
    )]))
    .snapshot(&[reaches_two()]);
    let text = report::report_text(&s, None, None);
    assert_eq!(
        listed_under(&text, "0x001014-0x00101f"),
        Some("reason given"),
        "{text}"
    );
    assert!(
        text.contains("(waiver: debug path kept on purpose)"),
        "the basis and reason are shown: {text}"
    );
    let json = report::report_json(&s, None, None);
    assert!(
        json["player_facing_static_only"]["reason_given"]
            .to_string()
            .contains("0x001014"),
        "{json}"
    );
    assert_eq!(
        expand(&s, "blocks.needs-reason", &ExpandOptions::default())["total"],
        0
    );
}

#[test]
fn a_shown_reason_also_counts_for_a_player_facing_block() {
    let s = reasons_world(reasons(vec![reason(
        "0x001014",
        "block",
        "shown",
        "unreachable: dead flag",
    )]))
    .snapshot(&[reaches_two()]);
    assert_eq!(
        expand(&s, "blocks.needs-reason", &ExpandOptions::default())["total"],
        0
    );
}

#[test]
fn an_inferred_reason_does_not_move_a_player_facing_block() {
    let s = reasons_world(reasons(vec![reason(
        "0x001014",
        "block",
        "inferred",
        "probably a debug path",
    )]))
    .snapshot(&[reaches_two()]);
    let text = report::report_text(&s, None, None);
    assert_eq!(
        listed_under(&text, "0x001014-0x00101f"),
        Some("needs a reason"),
        "{text}"
    );
    assert_eq!(
        item_ids(
            &expand(&s, "blocks.needs-reason", &ExpandOptions::default()),
            "start"
        ),
        vec!["0x001014"]
    );
}

#[test]
fn a_static_only_routine_with_a_reason_counts_as_unreached() {
    let s = reasons_world(reasons(vec![reason(
        "0x003000",
        "routine",
        "inferred",
        "left over from an earlier version",
    )]))
    .snapshot(&[reaches_two()]);
    let bomb = s.routine_at(BOMB).unwrap();
    assert!(bomb.unreached);
    assert!(
        !s.routine_at(ENEMY_FIRE).unwrap().unreached,
        "no reason given"
    );
    let text = report::report_text(&s, None, None);
    assert!(text.contains("1 unreached"), "{text}");
    let v = expand(&s, "routines.unreached", &ExpandOptions::default());
    assert_eq!(item_ids(&v, "name"), vec!["bomb"]);
}

#[test]
fn a_reason_for_code_that_runs_is_a_review_item() {
    let s = reasons_world(reasons(vec![reason(
        "0x001000",
        "block",
        "shown",
        "never runs",
    )]))
    .snapshot(&[reaches_two()]);
    let item = s
        .review
        .iter()
        .find(|r| r.kind == "reason-for-running-code")
        .unwrap_or_else(|| panic!("{:?}", s.review));
    assert!(
        item.detail.contains("reason given for code that runs"),
        "{}",
        item.detail
    );
    assert!(!s.routine_at(WEAPON).unwrap().unreached);
}

#[test]
fn a_reason_for_unknown_code_is_a_review_item() {
    let s = reasons_world(reasons(vec![reason("0x007700", "block", "shown", "x")]))
        .snapshot(&[reaches_two()]);
    assert!(
        s.review.iter().any(|r| r.kind == "reason-target-unknown"),
        "{:?}",
        s.review
    );
}

#[test]
fn a_reasons_file_with_a_bad_basis_is_refused_naming_the_path() {
    let e = parse_reasons(
        reasons(vec![reason("0x001014", "block", "hunch", "x")])
            .to_string()
            .as_bytes(),
        "reasons.json",
    )
    .unwrap_err();
    assert_eq!(e.path, "$.reasons[0].basis", "{e}");
    assert!(e.to_string().starts_with("reasons.json: "), "{e}");
}

// ── Routine statuses and LLM artifacts ───────────────────────────────────────

#[test]
fn a_routine_takes_its_status_from_its_role_claim_else_an_llm_purpose_else_open() {
    let mut w = reasons_world(reasons(vec![]));
    w.llm = LlmArtifacts {
        count: 3,
        purposes: [entity(ENEMY_FIRE)].into_iter().collect(),
    };
    let mut about_bomb = claim_json("owner.bomb", "owner", "Detonates the screen bomb");
    about_bomb["about"] = json!(["0x003000"]);
    let w = w.claims(claims_file(vec![about_bomb], vec![]));
    let s = w.snapshot(&[run("r1").executes(&[WEAPON, ENEMY_FIRE], 10)]);

    let weapon = s.routine_at(WEAPON).unwrap();
    assert_eq!(weapon.role.as_deref(), Some("routine.weapon"));
    assert_eq!(weapon.status, Status::Inferred);

    let fire = s.routine_at(ENEMY_FIRE).unwrap();
    assert_eq!(fire.role, None);
    assert!(fire.llm_purpose);
    assert_eq!(
        fire.status,
        Status::Inferred,
        "an LLM purpose never verifies, even when it runs"
    );

    let bomb = s.routine_at(BOMB).unwrap();
    assert_eq!(bomb.role.as_deref(), Some("owner.bomb"));
    assert_eq!(bomb.status, Status::Inferred);
}

#[test]
fn a_claim_about_an_address_inside_a_routine_anchors_to_it_but_is_not_its_role() {
    let mut inside = claim_json("owner.mid", "owner", "Clamps the shot counter");
    inside["about"] = json!(["0x00100a"]);
    let s = World::new()
        .claims(claims_file(vec![inside], vec![]))
        .snapshot(&[run("r1").executes(&[WEAPON], 10)]);

    let c = claim(&s, "owner.mid");
    assert_eq!(c.anchors, vec![entity(WEAPON)], "anchored to the routine");
    assert!(c.unresolved_about.is_empty());
    assert!(
        report::find_claim(&s, "0x00100a").is_some(),
        "findable by the interior address"
    );

    let weapon = s.routine_at(WEAPON).unwrap();
    assert_eq!(
        weapon.role, None,
        "an interior claim is not the routine's role"
    );
    assert_eq!(weapon.status, Status::Open, "the routine stays open");
}

#[test]
fn a_claim_about_the_entry_address_is_the_routines_role_but_an_interior_one_is_not() {
    let mut entry = claim_json("owner.entry", "owner", "Fires the weapon");
    entry["about"] = json!(["0x001000"]);
    let mut inside = claim_json("owner.mid", "owner", "Clamps the shot counter");
    inside["about"] = json!(["0x00100a"]);
    // Interior claim listed first so it would win on order alone.
    let s = World::new()
        .claims(claims_file(vec![inside, entry], vec![]))
        .snapshot(&[]);
    let weapon = s.routine_at(WEAPON).unwrap();
    assert_eq!(weapon.role.as_deref(), Some("owner.entry"));
    assert_eq!(weapon.status, Status::Inferred);
}

#[test]
fn a_claim_naming_the_entry_and_an_interior_address_is_the_routines_role() {
    let mut both = claim_json("owner.both", "owner", "Fires, then clamps");
    both["about"] = json!(["0x001000", "0x00100a"]);
    let s = World::new()
        .claims(claims_file(vec![both], vec![]))
        .snapshot(&[]);
    assert_eq!(
        s.routine_at(WEAPON).unwrap().role.as_deref(),
        Some("owner.both")
    );
}

#[test]
fn a_routine_with_nothing_said_about_it_is_open() {
    let s = World::new().snapshot(&[]);
    assert_eq!(s.routine_at(BOMB).unwrap().status, Status::Open);
}

#[test]
fn llm_artifacts_are_counted_but_are_never_claims() {
    let mut w = World::new();
    w.llm = LlmArtifacts {
        count: 3,
        purposes: [entity(ENEMY_FIRE)].into_iter().collect(),
    };
    let s = w.snapshot(&[]);
    assert_eq!(s.llm_artifacts, 3);
    assert_eq!(s.claims.len(), w.facts.len(), "only facts are claims here");
    let text = report::report_text(&s, None, None);
    assert!(text.contains("LLM artifacts 3 (all inferred)"), "{text}");
    assert_eq!(
        count_of(&report::report_json(&s, None, None)["llm_artifacts"]),
        3
    );
}

// ── Report: headline, sections, expansions, diff ─────────────────────────────

/// One claim of each status, a player-facing static-only block, a review item
/// and hidden code outside every routine.
fn report_world() -> (World, Vec<RunSpec>) {
    let mut w = reasons_world(reasons(vec![]));
    w.facts.push(fact_with(
        "rule.unknown",
        "rule",
        Some("weapons"),
        "unknown",
        json!({}),
        &[],
    ));
    let w = w.claims(claims_file(
        vec![
            with_check(
                claim_json("survey.verified", "survey", "The weapon runs"),
                json!({"executes": {"at": ["0x001000"]}}),
            ),
            with_check(
                claim_json(
                    "survey.contradicted",
                    "survey",
                    "The weapon runs only while b is held",
                ),
                json!({"executes_only_when": {"at": ["0x001000"], "when": {"var": "input", "held": "b"}}}),
            ),
            claim_json("ext.open", "external", "Holding fire charges a shot"),
            with_check(
                claim_json("ext.checked", "external", "The bomb clears the screen"),
                json!({"executes": {"at": ["0x003000"]}}),
            ),
        ],
        vec![],
    ));
    let spec = input_run("r1")
        .executes(&[0x1000, 0x100a], 10)
        .executes(&[ENEMY_FIRE, 0x8000], 10)
        .edge(0x2004, 0x5030, 30);
    (w, vec![spec])
}

#[test]
fn the_headline_counts_claims_by_status_and_unreached_routines() {
    let (w, specs) = report_world();
    let s = w.snapshot(&specs);
    let count = |st: Status| s.claims.iter().filter(|c| c.status == st).count();
    let text = report::report_text(&s, None, None);
    let headline = text.lines().nth(1).unwrap();
    assert!(headline.contains("0 unreached"), "{headline}");
    let claims = format!(
        "; claims {}: verified {}, inferred {}, contradicted {}, open {}",
        s.claims.len(),
        count(Status::Verified),
        count(Status::Inferred),
        count(Status::Contradicted),
        count(Status::Open)
    );
    assert!(headline.contains(&claims), "{headline}\nwanted {claims}");
    assert!(count(Status::Verified) >= 1 && count(Status::Contradicted) >= 1);
    assert!(count(Status::Open) >= 2, "ext.open and rule.unknown");

    let json = report::report_json(&s, None, None);
    assert_eq!(count_of(&json["claims"]["total"]), s.claims.len() as u64);
    for st in Status::ALL {
        assert_eq!(json["claims"][st.as_str()]["count"], count(st), "{st}");
        assert_eq!(
            json["claims"][st.as_str()]["expand"],
            format!("claims.{st}")
        );
    }
}

#[test]
fn the_topic_table_has_a_column_per_status() {
    let (w, specs) = report_world();
    let text = report::report_text(&w.snapshot(&specs), None, None);
    let header = text
        .lines()
        .find(|l| l.starts_with("topic"))
        .unwrap_or_else(|| panic!("{text}"));
    for col in ["verified", "inferred", "contradicted", "open"] {
        assert!(header.contains(col), "{header}");
    }
}

#[test]
fn the_report_sections_come_in_order_after_the_topic_table() {
    let (w, specs) = report_world();
    let s = w.snapshot(&specs);
    let text = report::report_text(&s, None, None);
    let pos = |needle: &str| {
        text.find(needle)
            .unwrap_or_else(|| panic!("{needle:?} missing:\n{text}"))
    };
    let order = [
        pos("\ntopic"),
        pos("contradicted claims: 1"),
        pos("external mechanics: 2"),
        pos("needs a reason"),
        pos("review items:"),
        pos("hidden code:"),
    ];
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{text}");
}

#[test]
fn external_mechanics_list_open_ones_first() {
    let (w, specs) = report_world();
    let s = w.snapshot(&specs);
    let json = report::report_json(&s, None, None);
    let ext = json["external_mechanics"]
        .as_array()
        .unwrap_or_else(|| panic!("{json}"));
    let ids: Vec<String> = ext
        .iter()
        .map(|e| e["id"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(ids, vec!["ext.open", "ext.checked"], "{json}");
    let text = report::report_text(&s, None, None);
    let open_line = line_with(&text, "ext.open");
    assert!(open_line.iter().any(|l| l.contains("(open)")), "{text}");
}

#[test]
fn review_items_are_counted_in_the_report() {
    let (w, specs) = report_world();
    let s = w.snapshot(&specs);
    assert!(!s.review.is_empty());
    let text = report::report_text(&s, None, None);
    assert!(
        text.contains(&format!("review items: {}", s.review.len())),
        "{text}"
    );
    let json = report::report_json(&s, None, None);
    assert!(
        json["review_items"].to_string().contains(&s.review[0].kind),
        "{json}"
    );
    let v = expand(&s, "review", &ExpandOptions::default());
    assert_eq!(v["total"], s.review.len());
}

#[test]
fn every_claim_expansion_key_works() {
    let (w, specs) = report_world();
    let s = w.snapshot(&specs);
    let all = expand(&s, "claims", &ExpandOptions::default());
    assert_eq!(all["total"], s.claims.len());
    for st in Status::ALL {
        let v = expand(&s, &format!("claims.{st}"), &ExpandOptions::default());
        let want: Vec<String> = s
            .claims
            .iter()
            .filter(|c| c.status == st)
            .map(|c| c.id.clone())
            .collect();
        let mut got = item_ids(&v, "id");
        got.sort();
        assert_eq!(got, want, "claims.{st}");
    }
    let ext = expand(&s, "claims.external", &ExpandOptions::default());
    assert_eq!(ext["total"], 2);
    for key in [
        "claims.perturbed",
        "routines.unreached",
        "blocks.needs-reason",
        "review",
    ] {
        assert!(
            report::expand(&s, key, &ExpandOptions::default()).is_ok(),
            "{key}"
        );
    }
}

#[test]
fn a_topic_filter_restricts_the_claim_expansions() {
    let (mut w, specs) = report_world();
    w.claims.push((
        "other.json".into(),
        claims_file(
            vec![json!({"id": "survey.audio", "origin": "survey", "topic": "audio", "text": "t"})],
            vec![],
        ),
    ));
    let s = w.snapshot(&specs);
    let audio = expand(
        &s,
        "claims",
        &ExpandOptions {
            topic: Some("audio".into()),
            ..Default::default()
        },
    );
    assert_eq!(item_ids(&audio, "id"), vec!["survey.audio"]);
}

#[test]
fn the_perturbed_expansion_lists_claims_with_set_aside_observations() {
    let s = aimed_shots().snapshot(&[invincible("p")]);
    let v = expand(&s, "claims.perturbed", &ExpandOptions::default());
    assert_eq!(item_ids(&v, "id"), vec!["survey.aimed-shots"]);
}

#[test]
fn the_diff_line_counts_claims_whose_status_changed() {
    let w = aimed_shots();
    let first = w.snapshot(&[run("r1").executes(&[WEAPON], 10)]);
    let second = w.snapshot(&[
        run("r1").executes(&[WEAPON], 10),
        run("r2").executes(&[ENEMY_FIRE], 20),
    ]);
    assert_eq!(
        report::diff_line(&second, Some(&first)),
        "changed: routines 1, blocks 1, hidden 0, claims 1"
    );
    let changed = report::expand_with(
        &second,
        Some(&first),
        "claims.changed",
        &ExpandOptions::default(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(item_ids(&changed, "id"), vec!["survey.aimed-shots"]);
    assert_eq!(report::diff_line(&first, None), "changed: first build");
}

#[test]
fn the_diff_lines_hidden_count_excludes_regions_inside_routines() {
    let w = World::new();
    let first = w.snapshot(&[run("r1").executes(&[WEAPON], 10)]);
    // 0x3080 lies in bomb's range but in none of its blocks.
    let inside = w.snapshot(&[run("r1").executes(&[WEAPON, 0x3080], 10)]);
    assert_eq!(
        report::diff_line(&inside, Some(&first)),
        "changed: routines 0, blocks 0, hidden 0, claims 0"
    );
    let outside = w.snapshot(&[run("r1").executes(&[WEAPON, 0x8000], 10)]);
    assert_eq!(
        report::diff_line(&outside, Some(&first)),
        "changed: routines 0, blocks 0, hidden 1, claims 0"
    );
}

// ── Truncated runs and the player-facing list ────────────────────────────────

fn truncation_note(truncated: Option<Value>) -> (String, Value) {
    let mut spec = reaches_two();
    spec.frames = 600;
    spec.truncated = truncated;
    let s = reasons_world(reasons(vec![])).snapshot(&[spec]);
    (
        report::report_text(&s, None, None),
        report::report_json(&s, None, None)["player_facing_static_only"].clone(),
    )
}

#[test]
fn a_run_truncated_before_its_end_is_noted_on_the_player_facing_list() {
    for truncated in [
        json!({"frame": 300, "reason": "budget"}),
        json!({"reason": "row cap"}),
    ] {
        let (text, json) = truncation_note(Some(truncated.clone()));
        assert!(
            text.contains("a run was truncated: r1"),
            "{truncated}\n{text}"
        );
        assert!(json.to_string().contains("r1"), "{truncated}\n{json}");
    }
}

#[test]
fn a_run_truncated_at_its_last_frame_is_not_noted() {
    for truncated in [Some(json!({"frame": 600, "reason": "end"})), None] {
        let (text, json) = truncation_note(truncated.clone());
        assert!(
            !text.contains("a run was truncated"),
            "{truncated:?}\n{text}"
        );
        assert!(!json.to_string().contains("r1"), "{truncated:?}\n{json}");
    }
}

// ── Determinism ──────────────────────────────────────────────────────────────

#[test]
fn the_order_of_records_in_a_claims_file_changes_nothing() {
    let (w, spec) = survey_bets();
    let mut file = w.claims[0].1.clone();
    file["claims"].as_array_mut().unwrap().reverse();
    let reversed = World::new().claims(file);

    let d = tempfile::tempdir().unwrap();
    let path = spec.write(d.path());
    let runs = vec![RunInput::Resolved(Box::new(
        load_run(&path, Some(CART)).unwrap(),
    ))];
    let a = w.evaluate(&runs);
    let b = reversed.evaluate(&runs);
    assert_eq!(
        serde_json::to_string(&a).unwrap(),
        serde_json::to_string(&b).unwrap()
    );
    assert_eq!(
        report::report_text(&a, None, None),
        report::report_text(&b, None, None)
    );
}

#[test]
fn evaluating_twice_gives_identical_snapshots() {
    let (w, spec) = survey_bets();
    let d = tempfile::tempdir().unwrap();
    let path = spec.write(d.path());
    let runs = vec![RunInput::Resolved(Box::new(
        load_run(&path, Some(CART)).unwrap(),
    ))];
    assert_eq!(
        serde_json::to_string(&w.evaluate(&runs)).unwrap(),
        serde_json::to_string(&w.evaluate(&runs)).unwrap()
    );
}

#[test]
fn an_unresolved_run_is_never_evidence() {
    let w = aimed_shots();
    let runs = vec![RunInput::Unresolved {
        id: "gone".into(),
        path: "/nonexistent/gone".into(),
        reason: "missing: coverage.jsonl".into(),
    }];
    let s = w.evaluate(&runs);
    let c = claim(&s, "survey.aimed-shots");
    assert_eq!(c.status, Status::Inferred);
    assert!(c.evidence.is_empty());
    assert!(c.not_evaluable.is_empty(), "an unresolved run is not asked");
}

// ── Dispatch ambiguity ───────────────────────────────────────────────────────

/// The jump table's targets replaced by `targets`.
fn jump_targets(w: &mut World, targets: &[u64]) {
    w.code.tables[0].targets = Some(targets.iter().map(|t| Some(*t)).collect());
}

#[test]
fn padding_targets_repeated_in_a_table_are_ambiguous_not_a_contradiction() {
    // Indices 2.. all point at the same default handler 0x5020; the claim says
    // two entries. A dispatch to the handler cannot be told from padding.
    let mut w = table_count(2);
    jump_targets(&mut w, &[0x5000, 0x5010, 0x5020, 0x5020, 0x5020]);
    let run = run("r1")
        .executes(&[ENEMY_FIRE], 10)
        .edge(0x2004, 0x5010, 100)
        .edge(0x2004, 0x5020, 101);
    let s = w.snapshot(&[run]);
    let c = claim(&s, "survey.jump-count");
    assert_ne!(c.status, Status::Contradicted, "{:?}", c.evidence);
    assert!(counted(c, Effect::Contradicts).is_empty());
    assert!(
        has_review(&s, "ambiguous-index", "TBL_9000"),
        "{:?}",
        s.review
    );
    let d = s.dispatch.iter().find(|d| d.name == "TBL_9000").unwrap();
    assert_eq!(d.observed, vec![1], "only the unique target counts");
    assert_eq!(d.highest, Some(1));
    assert_eq!(d.ambiguous, vec![2, 3, 4]);
    assert!(
        d.per_run.iter().all(|r| r.highest <= 1),
        "an ambiguous index is not part of the per-run highest: {:?}",
        d.per_run
    );
}

#[test]
fn a_target_that_is_also_called_directly_is_ambiguous_not_a_contradiction() {
    // 0x5030 (index 3) is dispatched to by the reader and also entered from
    // `bomb`, which does not read the table.
    let w = table_count(3);
    let run = run("r1")
        .executes(&[ENEMY_FIRE, BOMB], 10)
        .edge(0x2004, 0x5030, 100)
        .edge(0x3004, 0x5030, 101);
    let s = w.snapshot(&[run]);
    let c = claim(&s, "survey.jump-count");
    assert_ne!(c.status, Status::Contradicted, "{:?}", c.evidence);
    assert!(
        has_review(&s, "ambiguous-index", "TBL_9000"),
        "{:?}",
        s.review
    );
    let d = s.dispatch.iter().find(|d| d.name == "TBL_9000").unwrap();
    assert!(d.observed.is_empty());
    assert_eq!(d.highest, None);
    assert_eq!(d.ambiguous, vec![3]);
}

#[test]
fn a_target_entered_from_two_instructions_of_the_reader_is_ambiguous_with_a_review_item() {
    // Index 3 (0x5030) is entered from two different instructions of the
    // reader: at most one of them is the dispatch, and the edge data cannot
    // tell which. Not observed, not a contradiction, a review item.
    let w = table_count(3);
    let run = run("r1")
        .executes(&[ENEMY_FIRE], 10)
        .edge(0x2004, 0x5030, 100)
        .edge(0x2010, 0x5030, 101);
    let s = w.snapshot(&[run]);
    let c = claim(&s, "survey.jump-count");
    assert_eq!(c.status, Status::Inferred);
    assert!(counted(c, Effect::Contradicts).is_empty());
    assert!(
        has_review(&s, "ambiguous-index", "TBL_9000"),
        "{:?}",
        s.review
    );
    let d = s.dispatch.iter().find(|d| d.name == "TBL_9000").unwrap();
    assert!(d.observed.is_empty());
    assert_eq!(d.highest, None);
    assert_eq!(d.ambiguous, vec![3]);
}

#[test]
fn a_target_entered_from_one_instruction_of_the_reader_is_still_observed() {
    let w = table_count(4);
    let run = run("r1")
        .executes(&[ENEMY_FIRE], 10)
        .edge(0x2004, 0x5030, 100);
    let s = w.snapshot(&[run]);
    let d = s.dispatch.iter().find(|d| d.name == "TBL_9000").unwrap();
    assert_eq!(d.observed, vec![3]);
    assert!(d.ambiguous.is_empty());
    assert!(
        !s.review.iter().any(|r| r.kind == "ambiguous-index"),
        "{:?}",
        s.review
    );
    // Index 3 of 4 is the last index: a reader edge there does not verify.
    assert_ne!(claim(&s, "survey.jump-count").status, Status::Verified);
}

#[test]
fn a_unique_target_dispatched_from_a_reader_alongside_an_ambiguous_one_still_counts() {
    let w = table_count(3);
    let run = run("r1")
        .executes(&[ENEMY_FIRE, BOMB], 10)
        .edge(0x2004, 0x5000, 100)
        .edge(0x2004, 0x5030, 101)
        .edge(0x3004, 0x5030, 102);
    let s = w.snapshot(&[run]);
    let d = s.dispatch.iter().find(|d| d.name == "TBL_9000").unwrap();
    assert_eq!(d.observed, vec![0]);
    assert_eq!(d.ambiguous, vec![3]);
}

#[test]
fn a_table_with_no_ambiguity_has_no_ambiguous_index_review_item() {
    let s = table_count(4).snapshot(&[dispatching("r1", &[0, 1])]);
    assert!(
        !s.review.iter().any(|r| r.kind == "ambiguous-index"),
        "{:?}",
        s.review
    );
}

// ── Reasons file: owner and evidence ─────────────────────────────────────────

fn reasons_error(item: Value) -> ClaimsError {
    parse_reasons(reasons(vec![item]).to_string().as_bytes(), "reasons.json").unwrap_err()
}

#[test]
fn a_waiver_without_an_owner_is_refused() {
    let e = reasons_error(
        json!({"target": "0x002560", "kind": "block", "basis": "waiver",
                                 "reason": "accepted"}),
    );
    assert_eq!(e.path, "$.reasons[0].by", "{e}");
    let text = e.to_string();
    assert!(text.starts_with("reasons.json: "), "{text}");
    assert!(text.contains("0x002560"), "{text}");
}

#[test]
fn a_shown_reason_without_evidence_is_refused() {
    let e = reasons_error(
        json!({"target": "0x002580", "kind": "block", "basis": "shown",
                                 "reason": "flag never set"}),
    );
    assert_eq!(e.path, "$.reasons[0].evidence", "{e}");
    let text = e.to_string();
    assert!(text.starts_with("reasons.json: "), "{text}");
    assert!(text.contains("0x002580"), "{text}");
}

#[test]
fn an_inferred_reason_needs_neither_owner_nor_evidence() {
    let r = parse_reasons(
        reasons(vec![
            json!({"target": "0x00a000", "kind": "routine", "basis": "inferred",
                            "reason": "only called from the debug entry"}),
        ])
        .to_string()
        .as_bytes(),
        "reasons.json",
    )
    .unwrap();
    assert_eq!(r.len(), 1);
}

#[test]
fn a_waiver_with_an_owner_and_a_shown_reason_with_evidence_are_accepted() {
    let r = parse_reasons(
        reasons(vec![
            json!({"target": "0x002560", "kind": "block", "basis": "waiver",
                   "reason": "accepted", "by": "owner"}),
            json!({"target": "0x002580", "kind": "block", "basis": "shown",
                   "reason": "flag never set", "evidence": "capture notes"}),
        ])
        .to_string()
        .as_bytes(),
        "reasons.json",
    )
    .unwrap();
    assert_eq!(r.len(), 2);
}

// ── Headline: which reasons move a routine to unreached ──────────────────────

/// `weapon` (player-facing) is never reached; only `enemy_fire` runs.
fn weapon_static_only(reason_item: Value) -> Snapshot {
    reasons_world(reasons(vec![reason_item])).snapshot(&[run("r1").executes(&[ENEMY_FIRE], 10)])
}

#[test]
fn an_inferred_reason_leaves_a_player_facing_static_only_routine_static_only() {
    let s = weapon_static_only(reason("0x001000", "routine", "inferred", "probably dead"));
    let weapon = s.routine_at(WEAPON).unwrap();
    assert!(weapon.player_facing);
    assert!(!weapon.reached);
    assert!(
        !weapon.unreached,
        "inferred is not enough for player-facing code"
    );
    let text = report::report_text(&s, None, None);
    assert_eq!(
        listed_under(&text, "0x001000-0x00101f"),
        Some("needs a reason"),
        "{text}"
    );
    assert_eq!(
        item_ids(
            &expand(&s, "blocks.needs-reason", &ExpandOptions::default()),
            "start"
        ),
        vec!["0x001000", "0x00100a", "0x001014"]
    );
    let v = expand(&s, "routines.unreached", &ExpandOptions::default());
    assert!(!item_ids(&v, "name").contains(&"weapon".to_string()), "{v}");
}

#[test]
fn a_shown_or_waiver_reason_makes_a_player_facing_static_only_routine_unreached() {
    for basis in ["shown", "waiver"] {
        let s = weapon_static_only(reason("0x001000", "routine", basis, "dead code"));
        assert!(s.routine_at(WEAPON).unwrap().unreached, "{basis}");
        let v = expand(&s, "routines.unreached", &ExpandOptions::default());
        assert!(
            item_ids(&v, "name").contains(&"weapon".to_string()),
            "{basis}: {v}"
        );
    }
}

#[test]
fn an_inferred_reason_makes_a_non_player_facing_static_only_routine_unreached() {
    let s = weapon_static_only(reason("0x003000", "routine", "inferred", "left over"));
    let bomb = s.routine_at(BOMB).unwrap();
    assert!(!bomb.player_facing);
    assert!(bomb.unreached);
}

/// `enemy_fire` (two blocks, not player-facing) is never reached; only
/// `weapon` runs.
fn enemy_fire_static_only(items: Vec<Value>) -> Snapshot {
    reasons_world(reasons(items)).snapshot(&[run("r1").executes(&[WEAPON], 10)])
}

fn headline(s: &Snapshot) -> String {
    report::report_text(s, None, None)
        .lines()
        .nth(1)
        .unwrap()
        .to_string()
}

#[test]
fn a_reason_for_one_block_does_not_make_a_player_facing_routine_unreached() {
    for basis in ["shown", "waiver"] {
        let s = weapon_static_only(reason("0x001014", "block", basis, "debug path"));
        let weapon = s.routine_at(WEAPON).unwrap();
        assert!(!weapon.reached);
        assert!(
            !weapon.unreached,
            "{basis}: two of its three blocks still need a reason"
        );
        let v = expand(&s, "routines.unreached", &ExpandOptions::default());
        assert!(
            !item_ids(&v, "name").contains(&"weapon".to_string()),
            "{basis}: {v}"
        );
        assert!(!headline(&s).contains("1 unreached"), "{}", headline(&s));
        // The routine stays static-only; the other two blocks still need one.
        let needs = expand(&s, "blocks.needs-reason", &ExpandOptions::default());
        assert_eq!(
            item_ids(&needs, "start"),
            vec!["0x001000", "0x00100a"],
            "{basis}"
        );
    }
}

#[test]
fn a_shown_reason_on_every_block_makes_a_player_facing_routine_unreached() {
    let items: Vec<Value> = ["0x001000", "0x00100a", "0x001014"]
        .iter()
        .map(|b| reason(b, "block", "shown", "dead code"))
        .collect();
    let s = reasons_world(reasons(items)).snapshot(&[run("r1").executes(&[ENEMY_FIRE], 10)]);
    assert!(s.routine_at(WEAPON).unwrap().unreached);
    let v = expand(&s, "routines.unreached", &ExpandOptions::default());
    assert!(item_ids(&v, "name").contains(&"weapon".to_string()), "{v}");
    assert!(headline(&s).contains("1 unreached"), "{}", headline(&s));
}

#[test]
fn an_inferred_reason_among_the_block_reasons_keeps_a_player_facing_routine_static_only() {
    let s = reasons_world(reasons(vec![
        reason("0x001000", "block", "shown", "dead code"),
        reason("0x00100a", "block", "waiver", "dead code"),
        reason("0x001014", "block", "inferred", "looks dead"),
    ]))
    .snapshot(&[run("r1").executes(&[ENEMY_FIRE], 10)]);
    assert!(!s.routine_at(WEAPON).unwrap().unreached);
}

#[test]
fn a_reason_for_one_block_does_not_make_a_non_player_facing_routine_unreached() {
    let s = enemy_fire_static_only(vec![reason("0x002020", "block", "inferred", "left over")]);
    let fire = s.routine_at(ENEMY_FIRE).unwrap();
    assert!(!fire.player_facing);
    assert!(!fire.reached);
    assert!(!fire.unreached, "its other block has no reason");
}

#[test]
fn a_reason_for_every_block_makes_a_non_player_facing_routine_unreached() {
    let s = enemy_fire_static_only(vec![
        reason("0x002000", "block", "inferred", "left over"),
        reason("0x002020", "block", "inferred", "left over"),
    ]);
    assert!(s.routine_at(ENEMY_FIRE).unwrap().unreached);
}

#[test]
fn a_routine_reason_of_any_basis_makes_a_non_player_facing_routine_unreached() {
    for basis in ["inferred", "shown", "waiver"] {
        let s = enemy_fire_static_only(vec![reason("0x002000", "routine", basis, "left over")]);
        assert!(s.routine_at(ENEMY_FIRE).unwrap().unreached, "{basis}");
    }
}

// ── final_status: a supporting record must carry a hash and frames ───────────

fn record(effect: Effect, sha256: &str, first: u64, last: u64) -> EvidenceRecord {
    EvidenceRecord {
        effect,
        perturbed: false,
        run: "r1".into(),
        first,
        last,
        file: "coverage.jsonl".into(),
        sha256: sha256.into(),
        states: vec![],
        detail: "x".into(),
    }
}

#[test]
fn a_supporting_record_without_a_hash_or_with_bad_frames_does_not_verify() {
    let hash = "ab".repeat(32);
    for (why, rec) in [
        ("empty sha256", record(Effect::Supports, "", 5, 9)),
        ("first is 0", record(Effect::Supports, &hash, 0, 9)),
        ("last before first", record(Effect::Supports, &hash, 9, 5)),
    ] {
        assert_eq!(
            status::final_status(Status::Inferred, &[rec]),
            Status::Inferred,
            "{why}"
        );
    }
    assert_eq!(
        status::final_status(Status::Open, &[record(Effect::Supports, "", 5, 9)]),
        Status::Open
    );
}

#[test]
fn a_well_formed_supporting_record_verifies() {
    let hash = "ab".repeat(32);
    assert_eq!(
        status::final_status(Status::Inferred, &[record(Effect::Supports, &hash, 1, 1)]),
        Status::Verified
    );
}

#[test]
fn a_contradicting_record_contradicts_even_without_a_hash_or_frames() {
    assert_eq!(
        status::final_status(Status::Inferred, &[record(Effect::Contradicts, "", 0, 0)]),
        Status::Contradicted
    );
}
