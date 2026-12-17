//! The `--estimate` table: a row's basis (`calibrated from N calls` or
//! `uncalibrated`), its cost, and the column headers for each kind of
//! provider. Declared inside `run_control` so it can reach the row helpers.
//!
//! The header line is printed straight to stdout, so the header tests re-run
//! this test binary as a child process and read what it printed.

use std::process::Command;

use callimachus_core::indexing::pipeline::{IndexResult, PassEstimate};
use callimachus_llm::ProviderConfig;
use callimachus_llm::pricing::estimate_cost_usd;

use super::*;

const SONNET: &str = "claude-sonnet-5-5";

fn claude_code() -> ProviderConfig {
    ProviderConfig::ClaudeCode {
        claude_bin: None,
        model: Some(SONNET.into()),
        timeout_secs: None,
        calls_per_minute: Some(10),
        lean: true,
        effort: None,
        extra_args: vec![],
    }
}

fn anthropic_api() -> ProviderConfig {
    ProviderConfig::AnthropicApi {
        api_key: None,
        model: Some(SONNET.into()),
        effort: None,
        thinking: None,
        max_parallel_calls: None,
    }
}

fn profile(cfg: &ProviderConfig) -> EstimateProfile {
    EstimateProfile::for_provider(cfg, &GlobalConfig::default(), Some(8))
}

fn estimate(pass: &str, calibrated_from: Option<u64>) -> PassEstimate {
    PassEstimate {
        pass: pass.into(),
        model: SONNET.into(),
        entities: 12,
        calls: 12,
        input_tokens: 2_000_000,
        output_tokens: 500_000,
        raw_input_tokens: 1_900_000,
        calibrated_from,
    }
}

// ── rows ─────────────────────────────────────────────────────────────────────

#[test]
fn a_calibrated_row_says_how_many_calls_it_was_calibrated_from() {
    let row = estimate_row(&estimate("purpose", Some(37)), &profile(&claude_code()));
    assert_eq!(row.last().unwrap(), "calibrated from 37 calls");
}

#[test]
fn an_uncalibrated_row_says_so() {
    let row = estimate_row(&estimate("purpose", None), &profile(&claude_code()));
    assert_eq!(row.last().unwrap(), "uncalibrated");
}

#[test]
fn the_total_row_has_no_basis() {
    let mut total = estimate("total", Some(37));
    total.pass = "total".into();
    let row = estimate_row(&total, &profile(&claude_code()));
    assert_eq!(row.last().unwrap(), "");
}

#[test]
fn the_cost_column_prices_the_tokens_with_the_models_rates() {
    let e = estimate("purpose", None);
    let expected = format!(
        "${:.2}",
        estimate_cost_usd(SONNET, e.input_tokens, e.output_tokens)
    );
    assert_ne!(
        expected, "$0.00",
        "the fixture must be big enough to cost something"
    );

    for cfg in [claude_code(), anthropic_api()] {
        let row = estimate_row(&e, &profile(&cfg));
        // pass, entities, calls, input, output, time, cost, basis
        assert_eq!(row.len(), 8, "{row:?}");
        assert_eq!(row[0], "purpose");
        assert_eq!(row[3], "2000000");
        assert_eq!(row[4], "500000");
        assert_eq!(row[6], expected, "{row:?}");
    }
}

#[test]
fn a_dry_run_profile_has_no_cost_column() {
    let row = estimate_row(
        &estimate("purpose", None),
        &profile(&ProviderConfig::DryRun),
    );
    assert_eq!(row.len(), 7, "{row:?}");
    assert_eq!(row.last().unwrap(), "uncalibrated");
}

// ── what is printed ──────────────────────────────────────────────────────────

const PROFILE_ENV: &str = "ESTIMATE_TABLE_TEST_PROFILE";

/// Runs only inside a child process (see `printed`); a no-op otherwise.
#[test]
fn child_prints_the_estimate_table() {
    let Ok(kind) = std::env::var(PROFILE_ENV) else {
        return;
    };
    let cfg = match kind.as_str() {
        "claude-code" => claude_code(),
        "api" => anthropic_api(),
        _ => ProviderConfig::DryRun,
    };
    let result = IndexResult {
        estimates: vec![estimate("purpose", Some(25)), estimate("contract", None)],
        ..Default::default()
    };
    print_estimate(&result, &profile(&cfg), true);
}

/// What `print_estimate` prints for a provider kind.
fn printed(kind: &str) -> String {
    let module = module_path!();
    let path = format!(
        "{}::child_prints_the_estimate_table",
        module.split_once("::").expect("crate::module").1
    );
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &path, "--nocapture", "--test-threads=1"])
        .env(PROFILE_ENV, kind)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// The table's header line (the test harness may print its own text before it
/// on the same line).
fn header_of(out: &str) -> &str {
    out.lines()
        .find(|l| l.contains("PASS") && l.contains("EST_INPUT_TOK"))
        .map(|l| &l[l.find("PASS").unwrap()..])
        .unwrap_or_else(|| panic!("no table header in\n{out}"))
}

#[test]
fn a_claude_code_estimate_labels_its_cost_api_equivalent() {
    let out = printed("claude-code");
    let header = header_of(&out);
    assert!(header.contains("EST_USD (API-equivalent)"), "{header}");
    assert!(header.contains("BASIS"), "{header}");
    let purpose = out.lines().find(|l| l.starts_with("purpose")).unwrap();
    assert!(purpose.contains("calibrated from 25 calls"), "{purpose}");
    let contract = out.lines().find(|l| l.starts_with("contract")).unwrap();
    assert!(contract.contains("uncalibrated"), "{contract}");
    let total = out.lines().find(|l| l.starts_with("total")).unwrap();
    assert!(!total.contains("calibrated"), "{total}");
    // The cost of the purpose row is the priced tokens.
    let cost = format!("${:.2}", estimate_cost_usd(SONNET, 2_000_000, 500_000));
    assert!(purpose.contains(&cost), "{purpose} lacks {cost}");
}

#[test]
fn an_api_estimate_labels_its_cost_as_a_real_cost() {
    let out = printed("api");
    let header = header_of(&out);
    assert!(header.contains("EST_USD"), "{header}");
    assert!(!header.contains("API-equivalent"), "{header}");
}

#[test]
fn a_dry_run_estimate_has_no_cost_column_but_still_has_a_basis() {
    let out = printed("dry-run");
    let header = header_of(&out);
    assert!(!header.contains("EST_USD"), "{header}");
    assert!(header.contains("BASIS"), "{header}");
}
