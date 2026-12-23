use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum PressureBenefit {
    Tokens(#[schemars(range(max = 9007199254740991u64))] u64),
    Automatic(AutoBenefit),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub enum AutoBenefit {
    #[serde(rename = "auto")]
    Auto,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RangeNudge {
    #[schemars(schema_with = "ratio_schema")]
    pub min_context_limit_pct: f64,
    #[schemars(schema_with = "ratio_schema")]
    pub max_context_limit_pct: f64,
    #[schemars(schema_with = "ratio_schema")]
    pub emergency_threshold_pct: f64,
    #[schemars(schema_with = "ratio_schema")]
    pub growth_ratio: f64,
    #[schemars(range(min = 1, max = 9007199254740991u64))]
    pub growth_cap: u64,
    #[schemars(range(max = 9007199254740991u64))]
    pub min_growth_floor: u64,
    #[schemars(schema_with = "ratio_schema")]
    pub min_growth_ratio: f64,
    #[schemars(range(min = 1, max = 9007199254740991u64))]
    pub tier2_growth_multiplier: f64,
    pub min_pressure_benefit_tokens: PressureBenefit,
}
impl Default for RangeNudge {
    fn default() -> Self {
        Self {
            min_context_limit_pct: 0.45,
            max_context_limit_pct: 0.85,
            emergency_threshold_pct: 0.95,
            growth_ratio: 1.0 / 3.0,
            growth_cap: 100000,
            min_growth_floor: 20000,
            min_growth_ratio: 0.45,
            tier2_growth_multiplier: 1.5,
            min_pressure_benefit_tokens: PressureBenefit::Automatic(AutoBenefit::Auto),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RangeTiers {
    pub enabled: bool,
    #[schemars(range(min = 1, max = 9007199254740991u64))]
    pub tier2_trigger: usize,
    #[schemars(range(min = 1, max = 9007199254740991u64))]
    pub tier3_trigger: usize,
}
impl Default for RangeTiers {
    fn default() -> Self {
        Self {
            enabled: true,
            tier2_trigger: 5,
            tier3_trigger: 10,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RangeCompress {
    #[schemars(range(max = 9007199254740991u64))]
    pub min_compress_range: usize,
    #[schemars(range(min = 1, max = 9007199254740991u64))]
    pub min_summary_length: usize,
    #[schemars(range(min = 1, max = 9007199254740991u64))]
    pub max_summary_length: usize,
    #[schemars(range(max = 9007199254740991u64))]
    pub min_net_savings_tokens: u64,
}
impl Default for RangeCompress {
    fn default() -> Self {
        Self {
            min_compress_range: 5000,
            min_summary_length: 50,
            max_summary_length: 20000,
            min_net_savings_tokens: 1000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RangeSearch {
    #[schemars(range(min = 1, max = 9007199254740991u64))]
    pub default_limit: usize,
    #[schemars(range(min = 1, max = 9007199254740991u64))]
    pub max_limit: usize,
}
impl Default for RangeSearch {
    fn default() -> Self {
        Self {
            default_limit: 10,
            max_limit: 30,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RangeOutput {
    pub enabled: bool,
    #[schemars(range(min = 2000, max = 9007199254740991u64))]
    pub min_chars: usize,
}
impl Default for RangeOutput {
    fn default() -> Self {
        Self {
            enabled: true,
            min_chars: 20000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[derive(Default)]
pub struct RangeDecompress {
    pub full: bool,
}

impl crate::CompactionConfig {
    pub fn validate_range(&self) -> Result<(), String> {
        self.validate_range_field().map_err(|(_, message)| message)
    }

    pub(crate) fn validate_range_field(&self) -> Result<(), (&'static str, String)> {
        if self
            .cold_threshold_ratio
            .is_some_and(|v| !v.is_finite() || v <= 0.0 || v > 1.0)
        {
            return Err((
                "compaction.cold_threshold_ratio",
                "compaction cold_threshold_ratio must be finite and in (0, 1]".into(),
            ));
        }
        self.validate_nudge_ratios()?;
        self.validate_limits()?;
        self.validate_safe_integers()?;
        self.validate_protected_tools()
    }

    fn validate_protected_tools(&self) -> Result<(), (&'static str, String)> {
        if self.protected_tools.iter().any(|v| {
            v.is_empty()
                || v.chars().any(char::is_whitespace)
                || v.strip_suffix('*').unwrap_or(v).contains('*')
        }) {
            return Err((
                "compaction.protected_tools",
                "protected_tools requires names or trailing-* patterns".into(),
            ));
        }
        Ok(())
    }

    fn validate_nudge_ratios(&self) -> Result<(), (&'static str, String)> {
        let n = &self.nudge;
        for (key, value) in [
            (
                "compaction.nudge.min_context_limit_pct",
                n.min_context_limit_pct,
            ),
            (
                "compaction.nudge.max_context_limit_pct",
                n.max_context_limit_pct,
            ),
            (
                "compaction.nudge.emergency_threshold_pct",
                n.emergency_threshold_pct,
            ),
            ("compaction.nudge.growth_ratio", n.growth_ratio),
            ("compaction.nudge.min_growth_ratio", n.min_growth_ratio),
        ] {
            if !value.is_finite() || value <= 0.0 || value > 1.0 {
                return Err((key, "compaction ratios must be finite and in (0, 1]".into()));
            }
        }
        if n.min_context_limit_pct > n.max_context_limit_pct {
            return Err((
                "compaction.nudge.min_context_limit_pct",
                "compaction requires min_context_limit_pct <= max_context_limit_pct <= emergency_threshold_pct".into(),
            ));
        }
        if n.max_context_limit_pct > n.emergency_threshold_pct {
            return Err((
                "compaction.nudge.max_context_limit_pct",
                "compaction requires min_context_limit_pct <= max_context_limit_pct <= emergency_threshold_pct".into(),
            ));
        }
        if !n.tier2_growth_multiplier.is_finite()
            || !(1.0..=9007199254740991.0).contains(&n.tier2_growth_multiplier)
        {
            return Err((
                "compaction.nudge.tier2_growth_multiplier",
                "compaction tier2_growth_multiplier must be finite and >= 1".into(),
            ));
        }
        Ok(())
    }

    fn validate_limits(&self) -> Result<(), (&'static str, String)> {
        let checks = [
            (
                self.context_window_cap == 0,
                "compaction.context_window_cap",
            ),
            (
                self.fallback_context_window == 0,
                "compaction.fallback_context_window",
            ),
            (self.nudge.growth_cap == 0, "compaction.nudge.growth_cap"),
            (
                self.tiers.tier2_trigger == 0,
                "compaction.tiers.tier2_trigger",
            ),
            (
                self.tiers.tier3_trigger == 0,
                "compaction.tiers.tier3_trigger",
            ),
            (
                self.compress.min_summary_length == 0
                    || self.compress.min_summary_length > self.compress.max_summary_length,
                "compaction.compress.min_summary_length",
            ),
            (
                self.search.default_limit == 0 || self.search.default_limit > self.search.max_limit,
                "compaction.search.default_limit",
            ),
            (self.output.min_chars < 2000, "compaction.output.min_chars"),
        ];
        if let Some((_, key)) = checks.into_iter().find(|(invalid, _)| *invalid) {
            return Err((key, "Invalid compaction limits".into()));
        }
        Ok(())
    }

    fn validate_safe_integers(&self) -> Result<(), (&'static str, String)> {
        let n = &self.nudge;
        let integers = [
            ("compaction.context_window_cap", self.context_window_cap),
            (
                "compaction.fallback_context_window",
                self.fallback_context_window,
            ),
            (
                "compaction.preserve_recent_messages",
                self.preserve_recent_messages as u64,
            ),
            (
                "compaction.preserve_recent_tokens",
                self.preserve_recent_tokens,
            ),
            ("compaction.nudge.growth_cap", n.growth_cap),
            ("compaction.nudge.min_growth_floor", n.min_growth_floor),
            (
                "compaction.tiers.tier2_trigger",
                self.tiers.tier2_trigger as u64,
            ),
            (
                "compaction.tiers.tier3_trigger",
                self.tiers.tier3_trigger as u64,
            ),
            (
                "compaction.compress.min_compress_range",
                self.compress.min_compress_range as u64,
            ),
            (
                "compaction.compress.min_summary_length",
                self.compress.min_summary_length as u64,
            ),
            (
                "compaction.compress.max_summary_length",
                self.compress.max_summary_length as u64,
            ),
            (
                "compaction.compress.min_net_savings_tokens",
                self.compress.min_net_savings_tokens,
            ),
            (
                "compaction.search.default_limit",
                self.search.default_limit as u64,
            ),
            ("compaction.search.max_limit", self.search.max_limit as u64),
            ("compaction.output.min_chars", self.output.min_chars as u64),
        ];
        if let Some((key, _)) = integers
            .into_iter()
            .find(|(_, value)| *value > 9007199254740991)
        {
            return Err((key, "Compaction integers must be safe integers".into()));
        }
        if let PressureBenefit::Tokens(v) = n.min_pressure_benefit_tokens
            && v > 9007199254740991
        {
            return Err((
                "compaction.nudge.min_pressure_benefit_tokens",
                "Compaction integers must be safe integers".into(),
            ));
        }
        Ok(())
    }
    pub fn range_window(&self, window: u64) -> u64 {
        self.context_window_cap.min(if window == 0 {
            self.fallback_context_window
        } else {
            window
        })
    }
}

fn ratio_schema(_: &mut schemars::r#gen::SchemaGenerator) -> schemars::schema::Schema {
    use schemars::schema::{InstanceType, NumberValidation, SchemaObject};
    SchemaObject {
        instance_type: Some(InstanceType::Number.into()),
        number: Some(Box::new(NumberValidation {
            exclusive_minimum: Some(0.0),
            maximum: Some(1.0),
            ..Default::default()
        })),
        ..Default::default()
    }
    .into()
}

pub(crate) fn optional_ratio_schema(
    _: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    use schemars::schema::{InstanceType, NumberValidation, SchemaObject, SingleOrVec};
    SchemaObject {
        instance_type: Some(SingleOrVec::Vec(vec![
            InstanceType::Number,
            InstanceType::Null,
        ])),
        number: Some(Box::new(NumberValidation {
            exclusive_minimum: Some(0.0),
            maximum: Some(1.0),
            ..Default::default()
        })),
        ..Default::default()
    }
    .into()
}
