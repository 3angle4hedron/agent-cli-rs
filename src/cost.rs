//! Token accounting and an explicitly labelled cost **estimate**.
//!
//! Prices are public list prices per million tokens and are baked into the
//! binary as a convenience table. Every number this module produces is an
//! estimate: it ignores discounts, long-context tiers, batch pricing, taxes
//! and any provider-side rounding.

use crate::types::Usage;
use serde::{Deserialize, Serialize};

/// Multiplier applied to the input price for cache reads.
pub const CACHE_READ_MULTIPLIER: f64 = 0.10;
/// Multiplier applied to the input price for cache writes.
pub const CACHE_WRITE_MULTIPLIER: f64 = 1.25;

/// Label printed next to every cost figure this crate reports.
pub const COST_NOTE: &str = "estimate: list prices per million tokens, cache read 0.1x, cache write 1.25x; not a bill";

/// List price of one model family, US dollars per million tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pricing {
    /// Input tokens, USD per million.
    pub input_per_mtok: f64,
    /// Output tokens, USD per million.
    pub output_per_mtok: f64,
}

/// Price table for a model id or alias. Returns `None` for unknown models,
/// in which case cost stays at zero and callers say pricing is unknown.
///
/// The family is matched by substring so dated snapshots (`...-20260101`)
/// resolve the same as the base ids.
pub fn pricing_for(model: &str) -> Option<Pricing> {
    let id = model.to_ascii_lowercase();
    if id.contains("opus") {
        Some(Pricing {
            input_per_mtok: 15.0,
            output_per_mtok: 75.0,
        })
    } else if id.contains("sonnet") {
        Some(Pricing {
            input_per_mtok: 3.0,
            output_per_mtok: 15.0,
        })
    } else if id.contains("haiku") {
        Some(Pricing {
            input_per_mtok: 0.8,
            output_per_mtok: 4.0,
        })
    } else {
        None
    }
}

/// Estimated USD for one usage record under `pricing`.
pub fn cost_usd(usage: &Usage, pricing: Option<Pricing>) -> f64 {
    let Some(p) = pricing else {
        return 0.0;
    };
    let fresh = usage.input_tokens as f64 * p.input_per_mtok;
    let cache_write = usage.cache_creation_input_tokens as f64 * p.input_per_mtok * CACHE_WRITE_MULTIPLIER;
    let cache_read = usage.cache_read_input_tokens as f64 * p.input_per_mtok * CACHE_READ_MULTIPLIER;
    let output = usage.output_tokens as f64 * p.output_per_mtok;
    (fresh + cache_write + cache_read + output) / 1_000_000.0
}

/// Accumulated token counts for a session or a single turn.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CostTotals {
    /// Fresh input tokens.
    pub input_tokens: u64,
    /// Output tokens.
    pub output_tokens: u64,
    /// Cache-write input tokens.
    pub cache_creation_input_tokens: u64,
    /// Cache-read input tokens.
    pub cache_read_input_tokens: u64,
    /// Number of API calls that reported usage.
    pub requests: u64,
}

impl CostTotals {
    /// Fold one API response's usage into the totals.
    pub fn add(&mut self, usage: &Usage) {
        self.input_tokens = self.input_tokens.saturating_add(usage.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(usage.output_tokens);
        self.cache_creation_input_tokens = self
            .cache_creation_input_tokens
            .saturating_add(usage.cache_creation_input_tokens);
        self.cache_read_input_tokens = self
            .cache_read_input_tokens
            .saturating_add(usage.cache_read_input_tokens);
        self.requests = self.requests.saturating_add(1);
    }

    /// The totals as a plain [`Usage`].
    pub fn usage(&self) -> Usage {
        Usage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_creation_input_tokens: self.cache_creation_input_tokens,
            cache_read_input_tokens: self.cache_read_input_tokens,
        }
    }

    /// Estimated USD for these totals under `model`'s price table.
    pub fn usd(&self, model: &str) -> f64 {
        cost_usd(&self.usage(), pricing_for(model))
    }

    /// `$0.000123` style rendering of the estimate.
    pub fn usd_label(&self, model: &str) -> String {
        if pricing_for(model).is_none() {
            return "unknown (no price for this model)".to_string();
        }
        format!("${:.6}", self.usd(model))
    }
}

/// Human-readable one-line summary of a cost estimate.
pub fn summary_line(totals: &CostTotals, model: &str) -> String {
    format!(
        "tokens: {} in ({} cache write, {} cache read), {} out, {} request(s) · ~{} USD ({})",
        totals.input_tokens,
        totals.cache_creation_input_tokens,
        totals.cache_read_input_tokens,
        totals.output_tokens,
        totals.requests,
        totals.usd_label(model),
        COST_NOTE
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(input: u64, output: u64, write: u64, read: u64) -> Usage {
        Usage {
            input_tokens: input,
            output_tokens: output,
            cache_creation_input_tokens: write,
            cache_read_input_tokens: read,
        }
    }

    #[test]
    fn pricing_matches_families_and_dated_ids() {
        assert_eq!(pricing_for("claude-sonnet-5-5").unwrap().output_per_mtok, 15.0);
        assert_eq!(pricing_for("claude-sonnet-5-5-20260201").unwrap().input_per_mtok, 3.0);
        assert_eq!(pricing_for("CLAUDE-OPUS-5-5").unwrap().input_per_mtok, 15.0);
        assert_eq!(pricing_for("claude-haiku-5-5").unwrap().input_per_mtok, 0.8);
        assert!(pricing_for("my-local-model").is_none());
    }

    #[test]
    fn cost_math_matches_hand_calculation() {
        // 1M fresh in ($3) + 0.1M cache write ($3 * 1.25 * 0.1 = 0.375)
        // + 2M cache read ($3 * 0.1 * 2 = 0.6) + 0.5M out ($15 * 0.5 = 7.5) = 11.475
        let u = usage(1_000_000, 500_000, 100_000, 2_000_000);
        let p = pricing_for("claude-sonnet-5-5");
        let cost = cost_usd(&u, p);
        assert!((cost - 11.475).abs() < 1e-9, "cost was {cost}");
    }

    #[test]
    fn unknown_model_costs_zero_with_label() {
        let mut totals = CostTotals::default();
        totals.add(&usage(1_000, 1_000, 0, 0));
        assert_eq!(totals.usd("local-llm"), 0.0);
        assert!(totals.usd_label("local-llm").starts_with("unknown"));
        assert!(summary_line(&totals, "claude-haiku-5-5").contains("estimate"));
    }

    #[test]
    fn totals_accumulate_requests() {
        let mut totals = CostTotals::default();
        totals.add(&usage(5, 5, 0, 0));
        totals.add(&usage(5, 5, 10, 10));
        assert_eq!(totals.requests, 2);
        assert_eq!(totals.input_tokens, 10);
        assert_eq!(totals.output_tokens, 10);
        assert_eq!(totals.cache_read_input_tokens, 10);
        assert_eq!(totals.cache_creation_input_tokens, 10);
    }
}
