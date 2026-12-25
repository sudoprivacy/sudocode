//! Per-model request defaults and fallback cost estimates. Entitlements and
//! route-specific limits come from the active model catalog.

const DEFAULT_INPUT_COST_PER_MILLION: f64 = 15.0;
const DEFAULT_OUTPUT_COST_PER_MILLION: f64 = 75.0;
const DEFAULT_CACHE_CREATION_COST_PER_MILLION: f64 = 18.75;
const DEFAULT_CACHE_READ_COST_PER_MILLION: f64 = 1.5;

/// Per-million-token pricing used for cost estimation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPricing {
    pub input_cost_per_million: f64,
    pub output_cost_per_million: f64,
    pub cache_creation_cost_per_million: f64,
    pub cache_read_cost_per_million: f64,
}

impl ModelPricing {
    #[must_use]
    pub const fn default_sonnet_tier() -> Self {
        Self {
            input_cost_per_million: DEFAULT_INPUT_COST_PER_MILLION,
            output_cost_per_million: DEFAULT_OUTPUT_COST_PER_MILLION,
            cache_creation_cost_per_million: DEFAULT_CACHE_CREATION_COST_PER_MILLION,
            cache_read_cost_per_million: DEFAULT_CACHE_READ_COST_PER_MILLION,
        }
    }
}

/// Stable defaults shared by the CLI, preflight budgeting and Messages wire
/// builder. The live route can still impose a smaller output limit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClaudeDefaults {
    pub max_request_tokens: u32,
    pub effort: &'static str,
    pub sampling_supported: bool,
    pub pricing: ModelPricing,
}

/// Match exact wire IDs after the optional provider path. A provider, alias
/// or future version containing the same substring must not opt in by accident.
#[must_use]
pub fn claude_defaults(model: &str) -> Option<ClaudeDefaults> {
    let id = model.rsplit('/').next()?;
    // Standard global pricing per million tokens. Aggregated usage does not
    // distinguish cache TTLs, so estimates use the 5-minute write rate.
    // The router's reported cost remains authoritative for actual charges.
    let pricing = if id.eq_ignore_ascii_case("claude-opus-5-6") {
        ModelPricing {
            input_cost_per_million: 4.0,
            output_cost_per_million: 20.0,
            cache_creation_cost_per_million: 5.0,
            cache_read_cost_per_million: 0.20,
        }
    } else if id.eq_ignore_ascii_case("claude-sonnet-5-6") {
        ModelPricing {
            input_cost_per_million: 2.0,
            output_cost_per_million: 10.0,
            cache_creation_cost_per_million: 2.50,
            cache_read_cost_per_million: 0.10,
        }
    } else {
        return None;
    };
    Some(ClaudeDefaults {
        max_request_tokens: 128_000,
        effort: "medium",
        sampling_supported: false,
        pricing,
    })
}

/// Returns pricing metadata for a known model alias or family.
#[must_use]
pub fn pricing_for_model(model: &str) -> Option<ModelPricing> {
    if let Some(defaults) = claude_defaults(model) {
        return Some(defaults.pricing);
    }
    let normalized = model.to_ascii_lowercase();
    if normalized.contains("haiku") {
        return Some(ModelPricing {
            input_cost_per_million: 1.0,
            output_cost_per_million: 5.0,
            cache_creation_cost_per_million: 1.25,
            cache_read_cost_per_million: 0.1,
        });
    }
    if normalized.contains("opus") {
        return Some(ModelPricing {
            input_cost_per_million: 15.0,
            output_cost_per_million: 75.0,
            cache_creation_cost_per_million: 18.75,
            cache_read_cost_per_million: 1.5,
        });
    }
    if normalized.contains("sonnet") {
        return Some(ModelPricing::default_sonnet_tier());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{claude_defaults, pricing_for_model, ModelPricing};

    #[test]
    fn exact_wire_defaults_include_standard_global_prices() {
        for (model, input, output, write, read) in [
            ("claude-opus-5-6", 4.0, 20.0, 5.0, 0.20),
            ("claude-sonnet-5-6", 2.0, 10.0, 2.50, 0.10),
        ] {
            for id in [
                model.to_owned(),
                format!("vendor/{}", model.to_ascii_uppercase()),
            ] {
                let defaults = claude_defaults(&id).unwrap();
                assert_eq!(defaults.max_request_tokens, 128_000);
                assert_eq!(defaults.effort, "medium");
                assert!(!defaults.sampling_supported);
                assert_eq!(
                    pricing_for_model(&id),
                    Some(ModelPricing {
                        input_cost_per_million: input,
                        output_cost_per_million: output,
                        cache_creation_cost_per_million: write,
                        cache_read_cost_per_million: read,
                    })
                );
            }
        }
    }

    #[test]
    fn unrelated_ids_keep_legacy_behavior() {
        for id in [
            "claude-sonnet-5-60",
            "claude-opus-5-6/other",
            "mock-claude-opus-5-6",
            "claude-opus-5-5",
        ] {
            assert!(claude_defaults(id).is_none(), "{id}");
        }
        assert_eq!(
            pricing_for_model("claude-sonnet-4-6"),
            Some(ModelPricing::default_sonnet_tier())
        );
        assert_eq!(pricing_for_model("unlisted"), None);
    }
}
