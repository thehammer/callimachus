//! Calibrating `--estimate` from this corpus's own run log.
//!
//! The raw estimate renders every prompt exactly as the run would and counts
//! input with a characters-per-token rule, and assumes half of `max_tokens` as
//! output. Once the run log holds enough completed calls of a pass on the same
//! model, the estimate instead uses what those calls really used: their mean
//! output tokens, and the ratio of actual to estimated input tokens.

use sha2::{Digest, Sha256};

use crate::storage::run_log::RunRecord;

use super::pipeline::PassEstimate;

/// Completed calls of a pass and model needed before calibrating.
pub const CALIBRATION_MIN_CALLS: u64 = 20;

/// What recorded calls say about a pass.
#[derive(Debug, Clone, PartialEq)]
pub struct Calibration {
    /// Completed calls the figures come from.
    pub calls: u64,
    pub mean_output_tokens: f64,
    /// Actual input tokens over the input tokens the estimator predicted.
    pub input_ratio: f64,
}

/// The calibration for `pass` on `model` from `runs`, or `None` while fewer
/// than [`CALIBRATION_MIN_CALLS`] completed calls with recorded tokens exist.
pub fn calibration(runs: &[RunRecord], pass: &str, model: &str) -> Option<Calibration> {
    let (mut calls, mut input, mut estimated, mut output) = (0u64, 0u64, 0u64, 0u64);
    for r in runs {
        let s = &r.stats;
        let usable = r.pass == pass
            && r.status == "completed"
            && r.provider.as_deref() == Some(model)
            && s.requests_made.unwrap_or(0) > 0
            && s.estimated_input_tokens.unwrap_or(0) > 0;
        let (Some(tokens_in), Some(tokens_out)) = (s.tokens_in, s.tokens_out) else {
            continue;
        };
        if !usable {
            continue;
        }
        calls += s.requests_made.unwrap_or(0);
        input += tokens_in;
        estimated += s.estimated_input_tokens.unwrap_or(0);
        output += tokens_out;
    }
    (calls >= CALIBRATION_MIN_CALLS && estimated > 0).then(|| Calibration {
        calls,
        mean_output_tokens: output as f64 / calls as f64,
        input_ratio: input as f64 / estimated as f64,
    })
}

/// Re-express a raw estimate with a calibration. The number of calls is exact
/// either way; input and output tokens come from the calibration.
pub fn apply(estimate: &mut PassEstimate, calibration: &Calibration) {
    estimate.input_tokens =
        (estimate.raw_input_tokens as f64 * calibration.input_ratio).round() as u64;
    estimate.output_tokens =
        (estimate.calls as f64 * calibration.mean_output_tokens).round() as u64;
    estimate.calibrated_from = Some(calibration.calls);
}

/// Digest of an entity selection and grounding flags: the key under which a
/// run and the estimate made for it find each other. Order of `entities` does
/// not matter.
pub fn selection_digest(entities: &[String], grounding: Option<&str>) -> String {
    let mut specs: Vec<&str> = entities.iter().map(|s| s.trim()).collect();
    specs.sort_unstable();
    specs.dedup();
    let mut h = Sha256::new();
    for s in specs {
        h.update(s.as_bytes());
        h.update(b"\0");
    }
    h.update(b"\x01");
    h.update(grounding.unwrap_or("default").as_bytes());
    hex::encode(h.finalize())[..16].to_string()
}
