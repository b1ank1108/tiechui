//! Static reference pricing table for mainstream model families and model ID normalization.

use tiechui_model::Usage;

/// Per-million-token USD reference rates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TokenRates {
    /// Uncached input tokens ($ / 1M tokens).
    pub input: f64,
    /// Output tokens ($ / 1M tokens).
    pub output: f64,
    /// Prompt cache read tokens ($ / 1M tokens).
    pub cache_read: f64,
    /// Short-lived (5-minute) prompt cache write tokens ($ / 1M tokens).
    pub cache_write_5m: f64,
    /// Long-lived (1-hour) prompt cache write tokens ($ / 1M tokens).
    pub cache_write_1h: f64,
}

impl TokenRates {
    const fn flat_cache_write(input: f64, output: f64, cache_read: f64) -> Self {
        Self {
            input,
            output,
            cache_read,
            cache_write_5m: input,
            cache_write_1h: input,
        }
    }

    const fn tiered_cache_write(
        input: f64,
        output: f64,
        cache_read: f64,
        cache_write_5m: f64,
        cache_write_1h: f64,
    ) -> Self {
        Self {
            input,
            output,
            cache_read,
            cache_write_5m,
            cache_write_1h,
        }
    }
}

/// Higher-tier rates applied to the whole turn when prompt tokens strictly exceed `threshold_tokens`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LongContextTier {
    /// Prompt tokens (`input + cache_read + cache_write`) threshold.
    pub threshold_tokens: u64,
    pub rates: TokenRates,
}

/// Built-in static reference pricing entry for a model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPricing {
    pub standard: TokenRates,
    pub long_context: Option<LongContextTier>,
}

/// Token counts for pricing a single turn or request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BillableTokens {
    /// Uncached new input tokens.
    pub input: u64,
    /// Output tokens (includes reasoning tokens; reasoning is not billed separately).
    pub output: u64,
    /// Prompt cache read tokens.
    pub cache_read: u64,
    /// Total prompt cache write tokens (including `cache_write_1h`).
    pub cache_write: u64,
    /// Subset of `cache_write` retained for 1 hour.
    pub cache_write_1h: u64,
}

impl From<Usage> for BillableTokens {
    fn from(usage: Usage) -> Self {
        Self {
            input: usage.input,
            output: usage.output,
            cache_read: usage.cache_read,
            cache_write: usage.cache_write,
            cache_write_1h: usage.cache_write_1h,
        }
    }
}

impl ModelPricing {
    const fn simple(standard: TokenRates) -> Self {
        Self {
            standard,
            long_context: None,
        }
    }

    const fn with_long_context(
        standard: TokenRates,
        threshold_tokens: u64,
        long_rates: TokenRates,
    ) -> Self {
        Self {
            standard,
            long_context: Some(LongContextTier {
                threshold_tokens,
                rates: long_rates,
            }),
        }
    }

    /// Estimate turn cost in USD, applying `long_context` when prompt tokens exceed the threshold.
    pub fn estimate_cost_usd(&self, tokens: BillableTokens) -> f64 {
        let prompt_tokens = tokens
            .input
            .saturating_add(tokens.cache_read)
            .saturating_add(tokens.cache_write);
        let rates = match self.long_context {
            Some(tier) if prompt_tokens > tier.threshold_tokens => tier.rates,
            _ => self.standard,
        };
        let write_1h = tokens.cache_write_1h.min(tokens.cache_write);
        let write_5m = tokens.cache_write - write_1h;
        (tokens.input as f64 * rates.input
            + tokens.output as f64 * rates.output
            + tokens.cache_read as f64 * rates.cache_read
            + write_5m as f64 * rates.cache_write_5m
            + write_1h as f64 * rates.cache_write_1h)
            / 1_000_000.0
    }
}

struct PricingEntry {
    ids: &'static [&'static str],
    pricing: ModelPricing,
}

const CLAUDE_OPUS_4_5_PRICING: ModelPricing = ModelPricing::with_long_context(
    TokenRates::tiered_cache_write(5.0, 25.0, 0.5, 6.25, 10.0),
    200_000,
    TokenRates::tiered_cache_write(10.0, 37.5, 1.0, 12.5, 20.0),
);

const CLAUDE_OPUS_4_PRICING: ModelPricing =
    ModelPricing::simple(TokenRates::tiered_cache_write(15.0, 75.0, 1.5, 18.75, 30.0));

const CLAUDE_SONNET_4_PRICING: ModelPricing = ModelPricing::with_long_context(
    TokenRates::tiered_cache_write(3.0, 15.0, 0.3, 3.75, 6.0),
    200_000,
    TokenRates::tiered_cache_write(6.0, 22.5, 0.6, 7.5, 12.0),
);

const CLAUDE_SONNET_3_PRICING: ModelPricing =
    ModelPricing::simple(TokenRates::tiered_cache_write(3.0, 15.0, 0.3, 3.75, 6.0));

const CLAUDE_FABLE_5_2_PRICING: ModelPricing =
    ModelPricing::simple(TokenRates::tiered_cache_write(8.0, 40.0, 0.2, 10.0, 16.0));

const CLAUDE_FABLE_5_1_PRICING: ModelPricing =
    ModelPricing::simple(TokenRates::tiered_cache_write(10.0, 50.0, 0.25, 12.5, 20.0));

const CLAUDE_FABLE_5_PRICING: ModelPricing =
    ModelPricing::simple(TokenRates::tiered_cache_write(10.0, 50.0, 1.0, 12.5, 20.0));

const PRICING_TABLE: &[PricingEntry] = &[
    PricingEntry {
        ids: &["claude-fable-5-2", "claude-mythos-5-2"],
        pricing: CLAUDE_FABLE_5_2_PRICING,
    },
    PricingEntry {
        ids: &["claude-fable-5-1", "claude-mythos-5-1"],
        pricing: CLAUDE_FABLE_5_1_PRICING,
    },
    PricingEntry {
        ids: &["claude-fable-5", "claude-mythos-5"],
        pricing: CLAUDE_FABLE_5_PRICING,
    },
    PricingEntry {
        ids: &["claude-opus-5-5"],
        pricing: ModelPricing::simple(TokenRates::tiered_cache_write(4.0, 20.0, 0.2, 5.0, 8.0)),
    },
    PricingEntry {
        ids: &["claude-opus-5"],
        pricing: ModelPricing::simple(TokenRates::tiered_cache_write(5.0, 25.0, 0.5, 6.25, 10.0)),
    },
    PricingEntry {
        ids: &["claude-sonnet-5-5"],
        pricing: ModelPricing::simple(TokenRates::tiered_cache_write(2.0, 10.0, 0.1, 2.5, 4.0)),
    },
    PricingEntry {
        ids: &["claude-sonnet-5"],
        pricing: ModelPricing::simple(TokenRates::tiered_cache_write(2.0, 10.0, 0.2, 2.5, 4.0)),
    },
    PricingEntry {
        ids: &["claude-haiku-5-5", "claude-haiku-5"],
        pricing: ModelPricing::with_long_context(
            TokenRates::tiered_cache_write(0.1, 0.5, 0.01, 0.125, 0.2),
            100_000,
            TokenRates::tiered_cache_write(0.5, 2.5, 0.05, 0.625, 1.0),
        ),
    },
    PricingEntry {
        ids: &[
            "claude-opus-4-8",
            "claude-opus-4-7",
            "claude-opus-4-6",
            "claude-opus-4-5",
        ],
        pricing: CLAUDE_OPUS_4_5_PRICING,
    },
    PricingEntry {
        ids: &["claude-opus-4-1", "claude-opus-4", "claude-3-opus"],
        pricing: CLAUDE_OPUS_4_PRICING,
    },
    PricingEntry {
        ids: &["claude-sonnet-4-6", "claude-sonnet-4-5", "claude-sonnet-4"],
        pricing: CLAUDE_SONNET_4_PRICING,
    },
    PricingEntry {
        ids: &["claude-3-7-sonnet", "claude-3-5-sonnet", "claude-3-sonnet"],
        pricing: CLAUDE_SONNET_3_PRICING,
    },
    PricingEntry {
        ids: &["claude-haiku-4-5"],
        pricing: ModelPricing::simple(TokenRates::tiered_cache_write(1.0, 5.0, 0.1, 1.25, 2.0)),
    },
    PricingEntry {
        ids: &["claude-3-5-haiku"],
        pricing: ModelPricing::simple(TokenRates::tiered_cache_write(0.8, 4.0, 0.08, 1.0, 1.6)),
    },
    PricingEntry {
        ids: &["claude-3-haiku"],
        pricing: ModelPricing::simple(TokenRates::tiered_cache_write(0.25, 1.25, 0.03, 0.3, 0.5)),
    },
    PricingEntry {
        ids: &["gpt-6-astra"],
        pricing: ModelPricing::with_long_context(
            TokenRates::flat_cache_write(10.0, 50.0, 1.0),
            272_000,
            TokenRates::flat_cache_write(20.0, 75.0, 2.0),
        ),
    },
    PricingEntry {
        ids: &["gpt-6.1-sol", "gpt-6.2-sol"],
        pricing: ModelPricing::with_long_context(
            TokenRates::flat_cache_write(2.0, 10.0, 0.1),
            272_000,
            TokenRates::flat_cache_write(4.0, 15.0, 0.2),
        ),
    },
    PricingEntry {
        ids: &["gpt-6-sol"],
        pricing: ModelPricing::with_long_context(
            TokenRates::flat_cache_write(2.0, 10.0, 0.2),
            272_000,
            TokenRates::flat_cache_write(4.0, 15.0, 0.4),
        ),
    },
    PricingEntry {
        ids: &["gpt-6-luna"],
        pricing: ModelPricing::with_long_context(
            TokenRates::flat_cache_write(0.1, 0.5, 0.01),
            272_000,
            TokenRates::flat_cache_write(0.2, 0.75, 0.02),
        ),
    },
    PricingEntry {
        ids: &["gpt-5.6", "gpt-5.6-sol"],
        pricing: ModelPricing::with_long_context(
            TokenRates::flat_cache_write(4.0, 20.0, 0.4),
            272_000,
            TokenRates::flat_cache_write(8.0, 30.0, 0.8),
        ),
    },
    PricingEntry {
        ids: &["gpt-5.6-terra"],
        pricing: ModelPricing::with_long_context(
            TokenRates::flat_cache_write(2.0, 12.0, 0.2),
            272_000,
            TokenRates::flat_cache_write(4.0, 18.0, 0.4),
        ),
    },
    PricingEntry {
        ids: &["gpt-5.6-luna"],
        pricing: ModelPricing::with_long_context(
            TokenRates::flat_cache_write(0.2, 1.2, 0.02),
            272_000,
            TokenRates::flat_cache_write(0.4, 1.8, 0.04),
        ),
    },
    PricingEntry {
        ids: &["gpt-5.5"],
        pricing: ModelPricing::with_long_context(
            TokenRates::flat_cache_write(5.0, 30.0, 0.5),
            272_000,
            TokenRates::flat_cache_write(10.0, 45.0, 1.0),
        ),
    },
    PricingEntry {
        ids: &["gpt-5.5-pro", "gpt-5.4-pro"],
        pricing: ModelPricing::with_long_context(
            TokenRates::flat_cache_write(30.0, 180.0, 30.0),
            272_000,
            TokenRates::flat_cache_write(60.0, 270.0, 60.0),
        ),
    },
    PricingEntry {
        ids: &["gpt-5.4"],
        pricing: ModelPricing::with_long_context(
            TokenRates::flat_cache_write(2.5, 15.0, 0.25),
            272_000,
            TokenRates::flat_cache_write(5.0, 22.5, 0.5),
        ),
    },
    PricingEntry {
        ids: &["gpt-5.4-mini"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.75, 4.5, 0.075)),
    },
    PricingEntry {
        ids: &["gpt-5.4-nano"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.2, 1.25, 0.02)),
    },
    PricingEntry {
        ids: &[
            "gpt-5.3",
            "gpt-5.3-codex",
            "gpt-5.3-codex-spark",
            "gpt-5.2",
            "gpt-5.2-codex",
        ],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(1.75, 14.0, 0.175)),
    },
    PricingEntry {
        ids: &["gpt-5.2-pro"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(21.0, 168.0, 21.0)),
    },
    PricingEntry {
        ids: &[
            "gpt-5.1",
            "gpt-5.1-codex",
            "gpt-5.1-codex-max",
            "gpt-5",
            "gpt-5-codex",
        ],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(1.25, 10.0, 0.125)),
    },
    PricingEntry {
        ids: &["gpt-5-mini"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.25, 2.0, 0.025)),
    },
    PricingEntry {
        ids: &["gpt-5-nano"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.05, 0.4, 0.005)),
    },
    PricingEntry {
        ids: &["gpt-4.1"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(2.0, 8.0, 0.5)),
    },
    PricingEntry {
        ids: &["gpt-4.1-mini"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.4, 1.6, 0.1)),
    },
    PricingEntry {
        ids: &["gpt-4.1-nano"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.1, 0.4, 0.025)),
    },
    PricingEntry {
        ids: &["gpt-4o", "chatgpt-4o"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(2.5, 10.0, 1.25)),
    },
    PricingEntry {
        ids: &["gpt-4o-mini"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.15, 0.6, 0.075)),
    },
    PricingEntry {
        ids: &["o1"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(15.0, 60.0, 7.5)),
    },
    PricingEntry {
        ids: &["o3"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(2.0, 8.0, 0.5)),
    },
    PricingEntry {
        ids: &["o3-pro"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(20.0, 80.0, 20.0)),
    },
    PricingEntry {
        ids: &["o3-mini"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(1.1, 4.4, 0.55)),
    },
    PricingEntry {
        ids: &["o4-mini"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(1.1, 4.4, 0.275)),
    },
    PricingEntry {
        ids: &["codex-mini-latest", "codex-mini"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(1.5, 6.0, 0.375)),
    },
    PricingEntry {
        ids: &["gemini-3-pro", "gemini-3.1-pro", "gemini-3.5-pro"],
        pricing: ModelPricing::with_long_context(
            TokenRates::flat_cache_write(2.0, 12.0, 0.2),
            200_000,
            TokenRates::flat_cache_write(4.0, 18.0, 0.4),
        ),
    },
    PricingEntry {
        ids: &["gemini-3-flash", "gemini-3.1-flash", "gemini-3.5-flash"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.5, 3.0, 0.05)),
    },
    PricingEntry {
        ids: &["gemini-3.1-flash-lite", "gemini-3.5-flash-lite"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.25, 1.5, 0.025)),
    },
    PricingEntry {
        ids: &["gemini-2.5-pro"],
        pricing: ModelPricing::with_long_context(
            TokenRates::flat_cache_write(1.25, 10.0, 0.3125),
            200_000,
            TokenRates::flat_cache_write(2.5, 15.0, 0.625),
        ),
    },
    PricingEntry {
        ids: &["gemini-2.5-flash"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.3, 2.5, 0.075)),
    },
    PricingEntry {
        ids: &["gemini-2.5-flash-lite"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.1, 0.4, 0.025)),
    },
    PricingEntry {
        ids: &["gemini-2.0-flash"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.1, 0.4, 0.025)),
    },
    PricingEntry {
        ids: &["gemini-2.0-flash-lite"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.075, 0.3, 0.01875)),
    },
    PricingEntry {
        ids: &[
            "deepseek-chat",
            "deepseek-v3",
            "deepseek-v3.1",
            "deepseek-v3.2",
        ],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.28, 0.42, 0.028)),
    },
    PricingEntry {
        ids: &["deepseek-reasoner", "deepseek-r1"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.55, 2.19, 0.14)),
    },
    PricingEntry {
        ids: &["qwen3-coder-plus", "qwen-coder-plus"],
        pricing: ModelPricing::with_long_context(
            TokenRates::flat_cache_write(1.0, 5.0, 0.1),
            256_000,
            TokenRates::flat_cache_write(1.8, 9.0, 0.18),
        ),
    },
    PricingEntry {
        ids: &["qwen3-max"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(1.2, 6.0, 0.24)),
    },
    PricingEntry {
        ids: &["qwen-max"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(1.6, 6.4, 0.32)),
    },
    PricingEntry {
        ids: &["qwen-plus", "qwen3.5-plus", "qwen3.6-plus"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.4, 1.2, 0.08)),
    },
    PricingEntry {
        ids: &["qwen-turbo", "qwen-flash", "qwen3.5-flash", "qwen3.6-flash"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.05, 0.2, 0.01)),
    },
    PricingEntry {
        ids: &["qwq-plus", "qwq-32b"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.4, 1.2, 0.08)),
    },
    PricingEntry {
        ids: &["qwen2.5-coder-32b-instruct"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.3, 0.9, 0.06)),
    },
    PricingEntry {
        ids: &["glm-5", "glm-5-turbo", "glm-5.1"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(1.0, 3.2, 0.2)),
    },
    PricingEntry {
        ids: &["glm-4.7", "glm-4.6", "glm-4.5"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.6, 2.2, 0.11)),
    },
    PricingEntry {
        ids: &["glm-4.5-air"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.2, 1.1, 0.03)),
    },
    PricingEntry {
        ids: &["glm-4.7-flash", "glm-4.7-flashx", "glm-4.5-flash"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.07, 0.4, 0.01)),
    },
    PricingEntry {
        ids: &["kimi-k2.5", "kimi-k2.6"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.6, 3.0, 0.1)),
    },
    PricingEntry {
        ids: &[
            "kimi-k2",
            "kimi-k2-turbo",
            "kimi-k2-instruct",
            "kimi-k2-thinking",
            "kimi-k2-thinking-turbo",
        ],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.6, 2.5, 0.15)),
    },
    PricingEntry {
        ids: &["moonshot-v1-8k"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(0.2, 0.2, 0.05)),
    },
    PricingEntry {
        ids: &["moonshot-v1-32k"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(1.0, 1.0, 0.25)),
    },
    PricingEntry {
        ids: &["moonshot-v1-128k", "moonshot-v1-auto"],
        pricing: ModelPricing::simple(TokenRates::flat_cache_write(2.0, 2.0, 0.5)),
    },
];

const MODEL_ALIASES: &[(&str, &str)] = &[
    ("model_placeholder_m26", "claude-opus-4-6"),
    ("model_placeholder_m35", "claude-sonnet-4-6"),
    ("claude-sonnet-4-0", "claude-sonnet-4"),
    ("claude-opus-4-0", "claude-opus-4"),
    ("claude-sonnet-3-7", "claude-3-7-sonnet"),
    ("claude-sonnet-3-5", "claude-3-5-sonnet"),
    ("claude-sonnet-3", "claude-3-sonnet"),
    ("claude-sonnet-3-0", "claude-3-sonnet"),
    ("claude-3-0-sonnet", "claude-3-sonnet"),
    ("claude-haiku-3-5", "claude-3-5-haiku"),
    ("claude-haiku-3", "claude-3-haiku"),
    ("claude-haiku-3-0", "claude-3-haiku"),
    ("claude-3-0-haiku", "claude-3-haiku"),
    ("claude-opus-3", "claude-3-opus"),
    ("claude-opus-3-0", "claude-3-opus"),
    ("claude-3-0-opus", "claude-3-opus"),
];

const DOTTED_VENDOR_PREFIXES: &[&str] = &[
    "us.anthropic.",
    "eu.anthropic.",
    "apac.anthropic.",
    "global.anthropic.",
    "anthropic.",
    "openai.",
    "google.",
    "deepseek.",
    "qwen.",
    "zhipu.",
    "moonshot.",
];

const COLON_TAGS: &[&str] = &[
    "thinking", "xhigh", "high", "medium", "low", "minimal", "max", "ultra", "none", "auto",
    "free", "exacto", "extended", "beta", "latest", "preview", "online", "nitro", "floor",
];

const PAREN_TIERS: &[&str] = &[
    "thinking", "xhigh", "high", "medium", "low", "minimal", "max", "ultra", "none", "auto",
];

const TRAILING_EFFORT_AND_SNAPSHOT_TAGS: &[&str] = &[
    "-thinking",
    "-xhigh",
    "-high",
    "-medium",
    "-low",
    "-minimal",
    "-max",
    "-preview",
    "-latest",
    "-exp",
    "-beta",
];

/// Normalize a raw model identifier for static pricing lookup.
///
/// Strips provider namespaces, date/version/effort suffixes, and normalizes family-specific
/// dot/hyphen separators without collapsing distinct model tiers such as `o4-mini` or
/// `gemini-2.5-flash-lite`.
pub fn normalize_model_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.is_ascii() {
        return trimmed.to_ascii_lowercase();
    }
    let lower = trimmed.to_ascii_lowercase();
    let stripped = strip_prefixes_and_annotations(&lower);
    let mut current = canonicalize_family(&stripped);

    for _ in 0..5 {
        if exact_pricing(&current).is_some() {
            return current;
        }
        let Some(next) = strip_one_suffix(&current) else {
            break;
        };
        current = canonicalize_family(next);
    }
    current
}

/// Look up static reference pricing for `model` after normalizing its identifier.
/// Returns `None` for unpriced or unknown models.
pub fn model_pricing(model: &str) -> Option<ModelPricing> {
    let normalized = normalize_model_id(model);
    if normalized.is_empty() {
        return None;
    }
    exact_pricing(&normalized)
}

/// Estimate turn cost in USD using only the built-in static reference table.
/// Returns `None` if `model` is not in the reference table.
pub fn estimate_cost_usd(model: &str, tokens: BillableTokens) -> Option<f64> {
    model_pricing(model).map(|pricing| pricing.estimate_cost_usd(tokens))
}

/// Resolve turn cost in USD with strict precedence:
/// 1. Recorded `cost_nano_usd` when present.
/// 2. Built-in static reference pricing table after model ID normalization.
/// 3. `None` (unpriced; never falls back to a default rate).
pub fn resolve_cost_usd(
    model: &str,
    tokens: BillableTokens,
    recorded_cost_nano_usd: Option<u64>,
) -> Option<f64> {
    if let Some(nano) = recorded_cost_nano_usd {
        return Some(nano as f64 / 1_000_000_000.0);
    }
    estimate_cost_usd(model, tokens)
}

/// Convenience wrapper over [`resolve_cost_usd`] taking a [`tiechui_model::Usage`].
pub fn resolve_usage_cost_usd(model: &str, usage: Usage) -> Option<f64> {
    resolve_cost_usd(model, usage.into(), usage.cost_nano_usd)
}

fn exact_pricing(normalized: &str) -> Option<ModelPricing> {
    PRICING_TABLE
        .iter()
        .find(|entry| entry.ids.contains(&normalized))
        .map(|entry| entry.pricing)
}

fn strip_prefixes_and_annotations(lower: &str) -> String {
    let mut s = lower;
    if let Some((_, tail)) = s.rsplit_once('/')
        && !tail.is_empty()
    {
        s = tail;
    }
    for prefix in DOTTED_VENDOR_PREFIXES {
        if let Some(rest) = s.strip_prefix(prefix)
            && !rest.is_empty()
        {
            s = rest;
            break;
        }
    }
    if let Some(base) = strip_bracket_context(s) {
        s = base;
    }
    if let Some(base) = strip_parenthesized_tier(s) {
        s = base;
    }
    if let Some((base, tag)) = s.rsplit_once(':')
        && !base.is_empty()
        && (COLON_TAGS.contains(&tag)
            || (!tag.is_empty() && tag.bytes().all(|b| b.is_ascii_digit())))
    {
        s = base;
    }
    if let Some((base, at_tag)) = s.rsplit_once('@')
        && !base.is_empty()
        && is_at_version_tag(at_tag)
    {
        s = base;
    }
    if s.starts_with("claude-") {
        if let Some(base) = s.strip_suffix("-v1").or_else(|| s.strip_suffix("-v2"))
            && !base.is_empty()
        {
            s = base;
        }
        if let Some(base) = s.strip_suffix("-1m")
            && !base.is_empty()
        {
            s = base;
        }
    }
    s.trim().to_owned()
}

fn strip_bracket_context(s: &str) -> Option<&str> {
    let base = s.strip_suffix(']')?;
    let (prefix, inside) = base.rsplit_once('[')?;
    let valid = !prefix.is_empty()
        && !inside.is_empty()
        && inside.ends_with(['k', 'm'])
        && inside[..inside.len() - 1]
            .bytes()
            .all(|b| b.is_ascii_digit());
    valid.then_some(prefix.trim_end())
}

fn strip_parenthesized_tier(s: &str) -> Option<&str> {
    let inner = s.strip_suffix(')')?;
    let (prefix, tier) = inner.rsplit_once('(')?;
    let tier = tier.trim();
    (!prefix.is_empty() && PAREN_TIERS.contains(&tier)).then_some(prefix.trim_end())
}

fn is_at_version_tag(tag: &str) -> bool {
    matches!(tag, "latest" | "default" | "preview")
        || valid_compact_date(tag)
        || valid_iso_date(tag)
}

fn canonicalize_family(raw: &str) -> String {
    if let Some((_, target)) = MODEL_ALIASES.iter().find(|(alias, _)| *alias == raw) {
        return (*target).to_owned();
    }
    if raw.starts_with("claude-") {
        let hyphenated = raw.replace('.', "-");
        if let Some((_, target)) = MODEL_ALIASES
            .iter()
            .find(|(alias, _)| *alias == hyphenated.as_str())
        {
            return (*target).to_owned();
        }
        return hyphenated;
    }
    if let Some(dotted) = normalize_dotted_version_family(raw) {
        return dotted;
    }
    raw.to_owned()
}

/// Normalize hyphen-written `<major>-<minor>` into `<major>.<minor>` for families whose
/// canonical IDs use dots (`gpt-5.4`, `gemini-2.5-pro`, `deepseek-v3.2`, `glm-4.5`, `kimi-k2.5`, `qwen2.5`).
fn normalize_dotted_version_family(raw: &str) -> Option<String> {
    const PREFIXES: &[&str] = &["gpt-", "gemini-", "deepseek-v", "glm-", "kimi-k", "qwen"];
    let prefix = PREFIXES.iter().copied().find(|p| raw.starts_with(p))?;
    let rest = &raw[prefix.len()..];
    let bytes = rest.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_digit()
        || bytes[1] != b'-'
        || !bytes[2].is_ascii_digit()
    {
        return None;
    }
    let at_boundary = matches!(bytes.get(3), None | Some(b'-'));
    if !at_boundary {
        return None;
    }
    let mut out = String::with_capacity(raw.len());
    out.push_str(prefix);
    out.push(char::from(bytes[0]));
    out.push('.');
    out.push_str(&rest[2..]);
    Some(out)
}

fn strip_one_suffix(id: &str) -> Option<&str> {
    strip_hyphenated_date(id)
        .or_else(|| strip_compact_date(id))
        .or_else(|| strip_trailing_tag(id))
}

fn strip_trailing_tag(id: &str) -> Option<&str> {
    TRAILING_EFFORT_AND_SNAPSHOT_TAGS
        .iter()
        .find_map(|tag| id.strip_suffix(tag))
        .filter(|base| !base.is_empty())
}

fn strip_hyphenated_date(id: &str) -> Option<&str> {
    let (before_dd, dd) = id.rsplit_once('-')?;
    let (before_mm, mm) = before_dd.rsplit_once('-')?;
    if !valid_mmdd(mm, dd) {
        return None;
    }
    if before_mm.ends_with("-preview") || before_mm.ends_with("-exp") {
        return Some(before_mm);
    }
    let (base, yyyy) = before_mm.rsplit_once('-')?;
    (!base.is_empty() && in_range(yyyy, 4, 2020, 2039)).then_some(base)
}

fn strip_compact_date(id: &str) -> Option<&str> {
    let (base, tail) = id.rsplit_once('-')?;
    (!base.is_empty() && valid_compact_date(tail)).then_some(base)
}

fn valid_compact_date(tail: &str) -> bool {
    if !tail.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match tail.len() {
        8 => in_range(&tail[0..4], 4, 2020, 2039) && valid_mmdd(&tail[4..6], &tail[6..8]),
        6 => in_range(&tail[0..2], 2, 24, 39) && valid_mmdd(&tail[2..4], &tail[4..6]),
        4 => valid_mmdd(&tail[0..2], &tail[2..4]),
        3 => in_range(tail, 3, 1, 9),
        _ => false,
    }
}

fn valid_iso_date(date: &str) -> bool {
    let parts: Vec<&str> = date.split('-').collect();
    parts.len() == 3 && in_range(parts[0], 4, 2020, 2039) && valid_mmdd(parts[1], parts[2])
}

fn valid_mmdd(mm: &str, dd: &str) -> bool {
    in_range(mm, 2, 1, 12) && in_range(dd, 2, 1, 31)
}

fn in_range(digits: &str, len: usize, min: u32, max: u32) -> bool {
    digits.len() == len
        && digits.bytes().all(|b| b.is_ascii_digit())
        && digits
            .parse::<u32>()
            .is_ok_and(|value| (min..=max).contains(&value))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn approx_eq(actual: f64, expected: f64) {
        let diff = (actual - expected).abs();
        assert!(
            diff < 1e-9,
            "expected {expected}, got {actual} (diff={diff})"
        );
    }

    #[test]
    fn covers_all_seven_model_families() {
        let samples = [
            "claude-opus-4-6",
            "claude-opus-4-5",
            "claude-opus-4-1",
            "claude-opus-4",
            "claude-3-opus",
            "claude-sonnet-4-6",
            "claude-sonnet-4-5",
            "claude-sonnet-4",
            "claude-3-7-sonnet",
            "claude-3-5-sonnet",
            "claude-haiku-4-5",
            "claude-3-5-haiku",
            "claude-3-haiku",
            "gpt-5.4",
            "gpt-5.3-codex",
            "gpt-5.2",
            "gpt-5.1",
            "gpt-5",
            "gpt-5-mini",
            "gpt-5-nano",
            "gpt-4.1",
            "gpt-4.1-mini",
            "gpt-4.1-nano",
            "gpt-4o",
            "gpt-4o-mini",
            "o1",
            "o3",
            "o3-mini",
            "o4-mini",
            "codex-mini-latest",
            "gemini-2.5-pro",
            "gemini-2.5-flash",
            "gemini-2.5-flash-lite",
            "gemini-3-pro-preview",
            "gemini-3-flash-preview",
            "gemini-2.0-flash",
            "deepseek-chat",
            "deepseek-reasoner",
            "deepseek-v3",
            "deepseek-v3.1",
            "deepseek-v3.2",
            "deepseek-r1",
            "qwen3-coder-plus",
            "qwen3-max",
            "qwen-plus",
            "qwen-max",
            "qwen-turbo",
            "qwq-plus",
            "qwen2.5-coder-32b-instruct",
            "glm-4.5",
            "glm-4.5-air",
            "glm-4.6",
            "glm-4.7",
            "glm-5",
            "kimi-k2",
            "kimi-k2-thinking",
            "kimi-k2.5",
            "moonshot-v1-8k",
            "moonshot-v1-32k",
            "moonshot-v1-128k",
        ];
        for id in samples {
            assert!(
                model_pricing(id).is_some(),
                "expected pricing entry for {id}"
            );
        }
    }

    #[test]
    fn normalizes_prefixes_dates_efforts_and_separators_without_corrupting_tiers() {
        assert_eq!(
            normalize_model_id("claude-sonnet-4-5-20250929"),
            "claude-sonnet-4-5"
        );
        assert_eq!(
            normalize_model_id("anthropic/claude-sonnet-4.5:high"),
            "claude-sonnet-4-5"
        );
        assert_eq!(
            normalize_model_id("openrouter/anthropic/claude-sonnet-4.5:thinking"),
            "claude-sonnet-4-5"
        );
        assert_eq!(
            normalize_model_id("claude-sonnet-4-5@20250929"),
            "claude-sonnet-4-5"
        );
        assert_eq!(
            normalize_model_id("us.anthropic.claude-sonnet-4-5-20250929-v1:0"),
            "claude-sonnet-4-5"
        );
        assert_eq!(normalize_model_id("claude-opus-4-6[1m]"), "claude-opus-4-6");
        assert_eq!(
            normalize_model_id("claude-3.7-sonnet-20250219"),
            "claude-3-7-sonnet"
        );
        assert_eq!(
            normalize_model_id("claude-sonnet-3.5-20241022"),
            "claude-3-5-sonnet"
        );
        assert_eq!(
            normalize_model_id("openai/gpt-5.3-codex-xhigh"),
            "gpt-5.3-codex"
        );
        assert_eq!(normalize_model_id("gpt-5.3-codex(high)"), "gpt-5.3-codex");
        assert_eq!(normalize_model_id("gpt-5-mini-2025-08-07"), "gpt-5-mini");
        assert_eq!(normalize_model_id("o4-mini-2025-04-16"), "o4-mini");
        assert_eq!(normalize_model_id("o4-mini-high"), "o4-mini");
        assert_eq!(
            normalize_model_id("google/gemini-2.5-flash-lite-preview-06-17"),
            "gemini-2.5-flash-lite"
        );
        assert_eq!(normalize_model_id("gemini-3-pro-preview"), "gemini-3-pro");
        assert_eq!(normalize_model_id("deepseek-v3-2-exp"), "deepseek-v3.2");
        assert_eq!(normalize_model_id("deepseek-v3-0324"), "deepseek-v3");
        assert_eq!(normalize_model_id("kimi-k2-thinking"), "kimi-k2-thinking");
        assert_eq!(normalize_model_id("kimi-k2-0711-preview"), "kimi-k2");
        assert_eq!(normalize_model_id("qwen3-max-2025-09-23"), "qwen3-max");
        assert_eq!(
            normalize_model_id("qwen2-5-coder-32b-instruct"),
            "qwen2.5-coder-32b-instruct"
        );
        assert_eq!(
            normalize_model_id("gemini-2.5-pro-preview-05-06"),
            "gemini-2.5-pro"
        );
        assert_eq!(
            normalize_model_id("claude-sonnet-4-5-thinking"),
            "claude-sonnet-4-5"
        );
        assert_eq!(normalize_model_id("glm-4-7"), "glm-4.7");

        assert_ne!(
            model_pricing("gpt-5-mini").unwrap().standard.input,
            model_pricing("gpt-5").unwrap().standard.input
        );
        assert_ne!(
            model_pricing("gpt-5-nano").unwrap().standard.input,
            model_pricing("gpt-5-mini").unwrap().standard.input
        );
        assert_ne!(
            model_pricing("o4-mini").unwrap().standard.input,
            model_pricing("o3").unwrap().standard.input
        );
        assert_ne!(
            model_pricing("gemini-2.5-flash-lite")
                .unwrap()
                .standard
                .input,
            model_pricing("gemini-2.5-flash").unwrap().standard.input
        );
        assert_ne!(
            model_pricing("glm-4.5-air").unwrap().standard.input,
            model_pricing("glm-4.5").unwrap().standard.input
        );
    }

    #[test]
    fn differentiates_5m_and_1h_cache_writes() {
        let tokens = BillableTokens {
            input: 100_000,
            output: 50_000,
            cache_read: 50_000,
            cache_write: 40_000,
            cache_write_1h: 10_000,
        };
        let expected =
            (100_000.0 * 3.0 + 50_000.0 * 15.0 + 50_000.0 * 0.3 + 30_000.0 * 3.75 + 10_000.0 * 6.0)
                / 1_000_000.0;
        let actual = estimate_cost_usd("anthropic/claude-sonnet-4.5:high", tokens).unwrap();
        approx_eq(actual, expected);
    }

    #[test]
    fn applies_long_context_tier_above_threshold() {
        let at_threshold = BillableTokens {
            input: 100_000,
            output: 10_000,
            cache_read: 100_000,
            cache_write: 0,
            cache_write_1h: 0,
        };
        let standard_cost = estimate_cost_usd("claude-sonnet-4-5", at_threshold).unwrap();
        approx_eq(
            standard_cost,
            (100_000.0 * 3.0 + 10_000.0 * 15.0 + 100_000.0 * 0.3) / 1_000_000.0,
        );

        let above_threshold = BillableTokens {
            input: 100_001,
            output: 10_000,
            cache_read: 100_000,
            cache_write: 0,
            cache_write_1h: 0,
        };
        let long_cost = estimate_cost_usd("claude-sonnet-4-5", above_threshold).unwrap();
        approx_eq(
            long_cost,
            (100_001.0 * 6.0 + 10_000.0 * 22.5 + 100_000.0 * 0.6) / 1_000_000.0,
        );

        let gemini_long = estimate_cost_usd("google/gemini-2.5-pro", above_threshold).unwrap();
        approx_eq(
            gemini_long,
            (100_001.0 * 2.5 + 10_000.0 * 15.0 + 100_000.0 * 0.625) / 1_000_000.0,
        );
    }

    #[test]
    fn cost_resolution_prioritizes_recorded_nano_usd_and_leaves_unknown_unpriced() {
        let tokens = BillableTokens {
            input: 100_000,
            output: 100_000,
            ..Default::default()
        };
        let recorded = resolve_cost_usd("claude-sonnet-4-5", tokens, Some(1_234_567_890)).unwrap();
        approx_eq(recorded, 1.234_567_89);

        let custom_recorded =
            resolve_cost_usd("local/qwen3-coder-next", tokens, Some(42_000_000)).unwrap();
        approx_eq(custom_recorded, 0.042);

        let builtin = resolve_cost_usd("claude-sonnet-4-5", tokens, None).unwrap();
        approx_eq(builtin, 1.8);

        assert_eq!(
            resolve_cost_usd("local/qwen3-coder-next", tokens, None),
            None
        );
        assert_eq!(
            resolve_cost_usd("custom/unknown-model-v9", tokens, None),
            None
        );
        assert_eq!(resolve_cost_usd("", tokens, None), None);
    }
}
