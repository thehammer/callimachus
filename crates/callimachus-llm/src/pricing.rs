use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

/// Per-model pricing, USD per million tokens `(input, output)`.
/// Matched by prefix so dated variants (`claude-haiku-4-5-20251001`) resolve.
/// Update as rates change.
const RATES: &[(&str, f64, f64)] = &[
    ("claude-haiku-5-5", 0.10, 0.50),
    ("claude-sonnet-5-5", 2.00, 10.00),
    ("claude-opus-5-5", 4.00, 20.00),
    ("claude-haiku-4-5", 1.00, 5.00),
    ("claude-sonnet-4-6", 3.00, 15.00),
    // Historical: retired, kept so old artifacts still price.
    ("claude-sonnet-4-5", 3.00, 15.00),
    ("claude-opus-4-7", 5.00, 25.00),
];

/// Rates used for models not in [`RATES`]: Sonnet 5.5.
const FALLBACK_RATES: (f64, f64) = (2.00, 10.00);

fn rates_for(model: &str) -> (f64, f64) {
    if let Some(&(_, i, o)) = RATES.iter().find(|(prefix, ..)| model.starts_with(prefix)) {
        return (i, o);
    }
    static WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let first_time = WARNED
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(model.to_string());
    if first_time {
        tracing::warn!(
            "no pricing for model '{model}'; estimating cost with {} rates",
            crate::models::SONNET
        );
    }
    FALLBACK_RATES
}

pub fn estimate_cost_usd(model: &str, input_tokens: u64, output_tokens: u64) -> f64 {
    let (input_rate, output_rate) = rates_for(model);
    (input_tokens as f64 / 1_000_000.0) * input_rate
        + (output_tokens as f64 / 1_000_000.0) * output_rate
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn cost_zero_for_zero_tokens() {
        assert_eq!(estimate_cost_usd("claude-sonnet-5-5", 0, 0), 0.0);
    }

    #[test]
    fn per_model_rates() {
        let cases = [
            ("claude-haiku-5-5", 0.10, 0.50),
            ("claude-sonnet-5-5", 2.00, 10.00),
            ("claude-opus-5-5", 4.00, 20.00),
            ("claude-haiku-4-5", 1.00, 5.00),
            ("claude-sonnet-4-6", 3.00, 15.00),
            ("claude-sonnet-4-5", 3.00, 15.00),
            ("claude-opus-4-7", 5.00, 25.00),
        ];
        for (model, input, output) in cases {
            assert!(
                close(estimate_cost_usd(model, 1_000_000, 0), input),
                "{model} input"
            );
            assert!(
                close(estimate_cost_usd(model, 0, 1_000_000), output),
                "{model} output"
            );
        }
    }

    #[test]
    fn mixed_tokens() {
        // 500k in @ $2/M = $1.00; 100k out @ $10/M = $1.00
        assert!(close(
            estimate_cost_usd("claude-sonnet-5-5", 500_000, 100_000),
            2.00
        ));
    }

    #[test]
    fn dated_variants_match_by_prefix() {
        assert!(close(
            estimate_cost_usd("claude-haiku-4-5-20251001", 1_000_000, 0),
            1.00
        ));
        assert!(close(
            estimate_cost_usd("claude-sonnet-4-5-20250929", 1_000_000, 0),
            3.00
        ));
    }

    #[test]
    fn unknown_model_falls_back_to_sonnet_5_5_rates() {
        assert!(close(
            estimate_cost_usd("unknown-model", 1_000_000, 0),
            2.00
        ));
        assert!(close(
            estimate_cost_usd("unknown-model", 0, 1_000_000),
            10.00
        ));
    }
}
