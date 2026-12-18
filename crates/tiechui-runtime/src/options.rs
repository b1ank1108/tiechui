use tiechui_protocol::{ModelInfo, RuntimeOption, RuntimeOptions};

pub fn model_without_options(provider: &str, id: &str, context_window: u64) -> ModelInfo {
    ModelInfo {
        provider: provider.to_owned(),
        id: id.to_owned(),
        context_window,
        reasoning: false,
        thinking_levels: Vec::new(),
        runtime_options: Some(Default::default()),
    }
}

pub fn listed(choices: &[RuntimeOption], value: &str) -> bool {
    choices.iter().any(|choice| choice.value == value)
}

pub fn matching_preferences(
    requested: &RuntimeOptions,
    effective: &RuntimeOptions,
) -> RuntimeOptions {
    let matching = |preference: &Option<String>, value: &Option<String>| {
        if preference == value {
            preference.clone()
        } else {
            None
        }
    };
    RuntimeOptions {
        effort: matching(&requested.effort, &effective.effort),
        service_tier: matching(&requested.service_tier, &effective.service_tier),
    }
}

pub fn rejection(
    runtime: &str,
    sent: &RuntimeOptions,
    reported: &RuntimeOptions,
) -> Option<String> {
    for (name, expected, actual) in [
        ("effort", &sent.effort, &reported.effort),
        ("service_tier", &sent.service_tier, &reported.service_tier),
    ] {
        if let Some(value) = expected
            && expected != actual
        {
            return Some(format!(
                "{runtime} rejected {name} {value} (reported {})",
                actual.as_deref().unwrap_or("none")
            ));
        }
    }
    None
}

pub fn validate(model: &ModelInfo, patch: &RuntimeOptions) -> Result<(), String> {
    let Some(options) = &model.runtime_options else {
        return Err(format!("{} lists no runtime options", model.id));
    };
    if patch.is_empty() {
        return Err("set_runtime_options requires effort or service_tier".into());
    }
    for (name, value, choices) in [
        ("effort", &patch.effort, &options.efforts),
        ("service_tier", &patch.service_tier, &options.service_tiers),
    ] {
        if let Some(value) = value
            && !listed(choices, value)
        {
            let allowed = choices
                .iter()
                .map(|item| item.value.as_str())
                .collect::<Vec<_>>();
            return Err(format!(
                "{} does not support {name} {value} (available: {})",
                model.id,
                allowed.join(", ")
            ));
        }
    }
    Ok(())
}

pub fn resolve(
    model: &ModelInfo,
    requested: &RuntimeOptions,
    current: Option<&RuntimeOptions>,
) -> RuntimeOptions {
    let Some(options) = &model.runtime_options else {
        return RuntimeOptions::default();
    };
    let choose = |choices: &[RuntimeOption], candidates: [Option<&String>; 3]| {
        candidates
            .into_iter()
            .flatten()
            .find(|id| listed(choices, id))
            .cloned()
    };
    RuntimeOptions {
        effort: choose(
            &options.efforts,
            [
                requested.effort.as_ref(),
                current.and_then(|value| value.effort.as_ref()),
                options.default_effort.as_ref(),
            ],
        ),
        service_tier: choose(
            &options.service_tiers,
            [
                requested.service_tier.as_ref(),
                current.and_then(|value| value.service_tier.as_ref()),
                options.default_service_tier.as_ref(),
            ],
        ),
    }
}
