//! `chui setup`, which `chui` also runs while no provider is configured: one provider and model,
//! saved to the user profile and selected.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use futures::StreamExt;
#[cfg(test)]
use tests::ask;
use tiechui_config::{
    ApiKey, Config, ConfigPaths, ModelConfig, NetworkConfig, ProviderConfig, Wire,
};
use tiechui_model::{Content, Message, ModelId, ModelRequest, ReasoningLevel, Role};
#[cfg(not(test))]
use tiechui_tui::consent::ask;
use tiechui_tui::consent::{Answer, Input, Question};
use tokio_util::sync::CancellationToken;

const FORMATS: [(&str, Wire); 4] = [
    ("Anthropic Messages", Wire::AnthropicMessages),
    ("OpenAI Chat Completions", Wire::OpenaiCompletions),
    ("OpenAI Responses", Wire::OpenaiResponses),
    ("Google Gemini", Wire::GoogleGemini),
];

fn api_address_hint(wire: Wire) -> &'static str {
    match wire {
        Wire::GoogleGemini => {
            "/v1beta and the Gemini model path are added (or /models if a version/Vertex path is present); end with # to use the address exactly."
        }
        Wire::AnthropicMessages | Wire::OpenaiCompletions | Wire::OpenaiResponses => {
            "/v1 and the API path are added; end with # to use the address exactly."
        }
    }
}

/// `chui setup`.
pub(crate) async fn command() -> i32 {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        eprintln!("chui: setup asks questions and needs a terminal");
        return 2;
    }
    let paths = match std::env::current_dir()
        .map_err(|error| error.to_string())
        .and_then(|cwd| ConfigPaths::discover(&cwd).map_err(|error| error.to_string()))
    {
        Ok(paths) => paths,
        Err(message) => {
            eprintln!("chui: {message}");
            return 2;
        }
    };
    match run(&paths).await {
        Ok(Some(_)) => 0,
        Ok(None) => 1,
        Err(message) => {
            eprintln!("chui: {message}");
            2
        }
    }
}

/// Whether `chui` needs setup first: no provider is declared, so no session could open.
pub(crate) fn needed(paths: &ConfigPaths) -> bool {
    tiechui_config::load_providers(&paths.providers()).is_ok_and(|providers| providers.is_empty())
}

/// The user configuration alone: projects set neither providers nor the network.
pub(crate) fn user_config(user: &Path) -> Result<Config, String> {
    let paths = ConfigPaths {
        user: user.to_owned(),
        project: None,
    };
    tiechui_config::load(&paths, false, &toml::Table::new())
        .map(|loaded| loaded.config)
        .map_err(|e| e.to_string())
}

/// Asks, checks and saves; the selected `<provider>/<model>`, or `None` when the user quit.
pub(crate) async fn run(paths: &ConfigPaths) -> Result<Option<String>, String> {
    let taken = tiechui_config::load_providers(&paths.providers()).map_err(|e| e.to_string())?;
    let network = user_config(&paths.user)?.network;
    loop {
        let Some(format) = choose(
            "Welcome to Tiechui",
            vec!["Choose the API format. Run chui setup to add another provider later.".into()],
            FORMATS
                .iter()
                .map(|(label, _)| (*label).to_owned())
                .collect(),
        )?
        else {
            return Ok(None);
        };
        let wire = FORMATS[format].1;
        let Some(url) = text(
            "API address",
            vec![api_address_hint(wire).into()],
            "",
            false,
            |url| {
                (url.starts_with("https://") || url.starts_with("http://"))
                    .then(|| url.trim_end_matches('/').to_owned())
                    .ok_or("Start with https:// or http://.")
            },
        )?
        else {
            return Ok(None);
        };
        let Some((api_key, api_key_env)) = key()? else {
            return Ok(None);
        };
        let name = unique(host_name(&url), &taken);
        let mut config = ProviderConfig {
            wire,
            base_url: Some(url.clone()),
            api_key,
            api_key_env,
            compat: Default::default(),
            models: Vec::new(),
        };
        let cancel = CancellationToken::new();
        let listed = pending(
            "Fetching models…",
            tiechui_providers::list_models(&config, &network, &cancel),
        )
        .await;
        let Some(ids) = select_models(&config, &url, listed)? else {
            return Ok(None);
        };
        let Some(models) = declare_models(wire, &ids)? else {
            return Ok(None);
        };
        config.models = models;
        let model = format!("{name}/{}", ids[0]);
        if let Err(error) = pending(
            &format!("Checking {model}…"),
            check(&name, &config, &config.models[0], &network),
        )
        .await
        {
            match choose(
                "The check failed",
                vec![
                    error,
                    String::new(),
                    "providers.toml can be edited later.".into(),
                ],
                vec!["Save anyway".into(), "Start over".into(), "Quit".into()],
            )? {
                Some(0) => {}
                Some(1) => continue,
                _ => return Ok(None),
            }
        }
        save(paths, &name, &config, &model)?;
        let _ = writeln!(
            std::io::stdout(),
            "Saved {} to {} and selected {model} in {}.",
            match ids.len() {
                1 => "1 model".to_owned(),
                count => format!("{count} models"),
            },
            paths.providers().display(),
            paths.user.display()
        );
        return Ok(Some(model));
    }
}

/// `api_key` and `api_key_env`: the inline key, or the variable holding it.
type Key = (Option<ApiKey>, Option<String>);

fn key() -> Result<Option<Key>, String> {
    let choices = vec![
        "Paste a key, saved in providers.toml for you alone".to_owned(),
        "Read it from an environment variable".to_owned(),
    ];
    let Some(choice) = choose("API key", Vec::new(), choices)? else {
        return Ok(None);
    };
    Ok(match choice {
        0 => text("API key", Vec::new(), "", true, |key| {
            Ok::<_, &str>(key.to_owned())
        })?
        .map(|key| (Some(ApiKey(key)), None)),
        _ => text(
            "Environment variable",
            vec!["Export it in the shell that starts chui.".into()],
            "",
            false,
            |name| {
                is_set(name)
                    .then(|| name.to_owned())
                    .ok_or_else(|| format!("{name} is not set in this shell."))
            },
        )?
        .map(|name| (None, Some(name))),
    })
}

/// One request to the model with its declared limits, ended at its first event.
pub(crate) async fn check(
    name: &str,
    config: &ProviderConfig,
    model: &ModelConfig,
    network: &NetworkConfig,
) -> Result<(), String> {
    let provider =
        tiechui_providers::from_config(name, config, network).map_err(|e| e.to_string())?;
    let cancel = CancellationToken::new();
    let request = ModelRequest {
        disable_cache: true,
        short_cache: false,
        temporary_tail: 0,
        cache_key: None,
        model: ModelId(format!("{name}/{}", model.id)),
        messages: vec![Message {
            role: Role::User,
            content: vec![Content::Text {
                text: "Reply with OK.".into(),
                opaque: None,
            }],
            opaque: None,
        }],
        input_tokens: None,
        tools: Vec::new(),
        forbid_tools: false,
        max_output: None,
        reasoning: Some(ReasoningLevel::Low)
            .filter(|low| tiechui_providers::offered(model).contains(&Some(*low))),
    };
    let first = match provider.stream(request, cancel.clone()).await {
        Ok(mut stream) => stream.next().await,
        Err(error) => return Err(error.to_string()),
    };
    cancel.cancel();
    match first {
        Some(Err(error)) => Err(error.to_string()),
        _ => Ok(()),
    }
}

fn save(
    paths: &ConfigPaths,
    name: &str,
    config: &ProviderConfig,
    model: &str,
) -> Result<(), String> {
    let wire = toml::Value::try_from(config.wire).map_err(|e| e.to_string())?;
    let mut table = format!("[{name}]\nwire = {wire}\n");
    for (key, value) in [
        ("base_url", config.base_url.as_deref()),
        ("api_key", config.api_key.as_ref().map(|key| key.0.as_str())),
        ("api_key_env", config.api_key_env.as_deref()),
    ] {
        if let Some(value) = value {
            table += &format!("{key} = {}\n", toml::Value::from(value));
        }
    }
    for declared in &config.models {
        append_model_table(&mut table, name, declared)?;
    }
    let file = paths.providers();
    tiechui_config::add_provider(&file, name, &table).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    if config.api_key.is_some() {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("{}: {e}", file.display()))?;
    }
    tiechui_config::save_preference(&paths.user, "model", model.into()).map_err(|e| e.to_string())
}

fn append_model_table(
    table: &mut String,
    name: &str,
    declared: &ModelConfig,
) -> Result<(), String> {
    *table += &format!(
        "\n[[{name}.models]]\nid = {}\ncontext_window = {}\nmax_output = {}\nreasoning = {}\n",
        toml::Value::from(declared.id.as_str()),
        declared.context_window,
        declared.max_output,
        declared.reasoning,
    );
    if declared.thinking != tiechui_config::Thinking::default() {
        let thinking = toml::Value::try_from(declared.thinking).map_err(|e| e.to_string())?;
        *table += &format!("thinking = {thinking}\n");
    }
    if let Some(levels) = declared
        .thinking_levels
        .as_ref()
        .filter(|levels| !levels.is_empty())
    {
        *table += &format!("thinking_levels = {}\n", format_thinking_levels(levels));
    }
    *table += &format!("images = {}\n", declared.images);
    Ok(())
}

fn select_models(
    config: &ProviderConfig,
    url: &str,
    listed: Result<Vec<String>, tiechui_providers::ProviderError>,
) -> Result<Option<Vec<String>>, String> {
    if let Some(bound) = tiechui_providers::bound_exact_model(config) {
        return select_bound_model(url, bound, listed);
    }
    let single_only = config.wire == Wire::GoogleGemini && url.ends_with('#');
    match listed {
        Ok(ids) if !ids.is_empty() => {
            let body = model_list_body(url, ids.len(), single_only);
            search("Models", body, ids, !single_only)
        }
        listed => {
            let reason = match listed {
                Err(error) => format!("The models could not be listed: {error}"),
                Ok(_) => "The service lists no models.".into(),
            };
            text("Model id", vec![reason], "", false, |id| {
                Ok::<_, &str>(vec![id.to_owned()])
            })
        }
    }
}

fn select_bound_model(
    url: &str,
    bound: String,
    listed: Result<Vec<String>, tiechui_providers::ProviderError>,
) -> Result<Option<Vec<String>>, String> {
    let mut body = Vec::new();
    if let Err(error) = listed {
        body.push(format!("The models could not be listed: {error}"));
    }
    body.push(format!("Exact endpoint {url} is bound to model {bound}."));
    Ok(choose("Models", body, vec![bound.clone()])?.map(|_| vec![bound]))
}

fn model_list_body(url: &str, count: usize, single_only: bool) -> Vec<String> {
    if single_only {
        vec![format!(
            "{count} models at {url}. An exact # Gemini endpoint serves one model. Type to \
             search, or enter an id that is not listed."
        )]
    } else {
        vec![format!(
            "{count} models at {url}. Space checks several; the first is selected. Type to \
             search, or enter an id that is not listed."
        )]
    }
}

fn declare_models(wire: Wire, ids: &[String]) -> Result<Option<Vec<ModelConfig>>, String> {
    let resolved: Vec<(&str, Option<tiechui_providers::ModelPreset>)> = ids
        .iter()
        .map(|id| (id.as_str(), tiechui_providers::model_preset(id)))
        .collect();
    let unmatched: Vec<&str> = resolved
        .iter()
        .filter_map(|(id, preset)| preset.is_none().then_some(*id))
        .collect();
    if unmatched.is_empty() {
        return Ok(Some(
            resolved
                .into_iter()
                .filter_map(|(id, preset)| Some(preset?.to_model_config_for_wire(id, wire)))
                .collect(),
        ));
    }
    let subject = match unmatched.as_slice() {
        [id] => (*id).to_owned(),
        many => format!("each of the {} models", many.len()),
    };
    let Some((context_window, max_output, reasoning)) = prompt_capabilities(&subject)? else {
        return Ok(None);
    };
    Ok(Some(
        resolved
            .into_iter()
            .map(|(id, preset)| match preset {
                Some(preset) => preset.to_model_config_for_wire(id, wire),
                None => manual_model_config(id, wire, context_window, max_output, reasoning),
            })
            .collect(),
    ))
}

fn manual_model_config(
    id: &str,
    wire: Wire,
    context_window: u64,
    max_output: u64,
    reasoning: bool,
) -> ModelConfig {
    let mut model = ModelConfig {
        id: id.to_owned(),
        cache_retention: Default::default(),
        prices: None,
        fallback_models: Vec::new(),
        context_window,
        max_output,
        reasoning,
        thinking: Default::default(),
        thinking_levels: None,
        compat: None,
        images: false,
    };
    tiechui_providers::apply_wire_defaults(&mut model, wire);
    model
}

fn prompt_capabilities(subject: &str) -> Result<Option<(u64, u64, bool)>, String> {
    let Some(context_window) = text(
        "Context window",
        vec![format!(
            "The most tokens {subject} reads at once, such as 200000 or 1m."
        )],
        "200000",
        false,
        tokens,
    )?
    else {
        return Ok(None);
    };
    let Some(max_output) = text(
        "Max output",
        vec![format!("The most tokens {subject} writes in one reply.")],
        "32000",
        false,
        tokens,
    )?
    else {
        return Ok(None);
    };
    let Some(reasoning) = choose(
        "Reasoning",
        vec![format!(
            "Does {subject} think before answering? Thinking levels need it."
        )],
        vec!["Yes".into(), "No".into()],
    )?
    else {
        return Ok(None);
    };
    Ok(Some((context_window, max_output, reasoning == 0)))
}

fn format_thinking_levels(
    levels: &BTreeMap<tiechui_config::ThinkingLevel, tiechui_config::ThinkingLevelValue>,
) -> String {
    use tiechui_config::{ThinkingLevel, ThinkingLevelValue};
    let entries: Vec<String> = levels
        .iter()
        .map(|(level, value)| {
            let key = match level {
                ThinkingLevel::Off => "off",
                ThinkingLevel::Minimal => "minimal",
                ThinkingLevel::Low => "low",
                ThinkingLevel::Medium => "medium",
                ThinkingLevel::High => "high",
                ThinkingLevel::Xhigh => "xhigh",
                ThinkingLevel::Max => "max",
            };
            let val = match value {
                ThinkingLevelValue::Wire(wire) => toml::Value::from(wire.as_str()).to_string(),
                ThinkingLevelValue::Unsupported(_) => "false".to_owned(),
            };
            format!("{key} = {val}")
        })
        .collect();
    format!("{{ {} }}", entries.join(", "))
}

/// A gateway's provider name: the host's main label, such as `deepseek` for `api.deepseek.com`.
fn host_name(url: &str) -> String {
    let host = url
        .split_once("://")
        .map_or(url, |(_, rest)| rest)
        .split(['/', ':'])
        .next()
        .unwrap_or_default()
        .to_lowercase();
    if host.parse::<std::net::Ipv4Addr>().is_ok() {
        return "local".into();
    }
    let labels: Vec<&str> = host.split('.').filter(|label| *label != "api").collect();
    let label = labels
        .get(labels.len().saturating_sub(2))
        .copied()
        .unwrap_or_default();
    if !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        label.to_owned()
    } else {
        "gateway".into()
    }
}

/// `name`, or `name-2`, `name-3`… when it is taken.
fn unique(name: String, taken: &BTreeMap<String, ProviderConfig>) -> String {
    (1..)
        .map(|n| match n {
            1 => name.clone(),
            n => format!("{name}-{n}"),
        })
        .find(|candidate| !taken.contains_key(candidate))
        .unwrap_or(name)
}

/// A positive token count; `k` and `m` suffixes scale it.
fn tokens(text: &str) -> Result<u64, &'static str> {
    let text = text.to_lowercase().replace(['_', ','], "");
    let (digits, scale) = match text.as_bytes().last() {
        Some(b'k') => (&text[..text.len() - 1], 1_000),
        Some(b'm') => (&text[..text.len() - 1], 1_000_000),
        _ => (text.as_str(), 1),
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|count| count.checked_mul(scale))
        .filter(|count| *count > 0)
        .ok_or("Enter a positive number of tokens.")
}

fn is_set(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| !value.is_empty())
}

/// Shows `label` until `work` finishes.
async fn pending<T>(label: &str, work: impl Future<Output = T>) -> T {
    let mut out = std::io::stdout();
    let _ = write!(out, "\n  {label}");
    let _ = out.flush();
    let result = work.await;
    let _ = write!(out, "\r\x1b[2K\x1b[1A");
    let _ = out.flush();
    result
}

fn prompt(question: Question) -> Result<Option<Answer>, String> {
    match ask(&question).map_err(|e| e.to_string())? {
        Answer::Dismissed | Answer::Interrupted => Ok(None),
        answer => Ok(Some(answer)),
    }
}

fn choose(title: &str, body: Vec<String>, choices: Vec<String>) -> Result<Option<usize>, String> {
    Ok(prompt(Question {
        title: title.into(),
        body,
        choices,
        dismiss: "quit",
        input: None,
        multiple: false,
    })?
    .and_then(|answer| match answer {
        Answer::Choice(index) => Some(index),
        _ => None,
    }))
}

/// The checked choices, or the typed text when none matches it.
fn search(
    title: &str,
    body: Vec<String>,
    choices: Vec<String>,
    multiple: bool,
) -> Result<Option<Vec<String>>, String> {
    let question = Question {
        title: title.into(),
        body,
        choices,
        dismiss: "quit",
        input: Some(Input {
            text: String::new(),
            secret: false,
        }),
        multiple,
    };
    Ok(match ask(&question).map_err(|e| e.to_string())? {
        Answer::Choice(index) => Some(vec![question.choices[index].clone()]),
        Answer::Choices(indices) => Some(
            indices
                .into_iter()
                .take(if multiple { usize::MAX } else { 1 })
                .map(|index| question.choices[index].clone())
                .collect(),
        ),
        Answer::Text(text) => Some(vec![text]),
        _ => None,
    })
}

/// Typed text that `parse` accepts; its error is shown and the question asked again.
fn text<T, E: std::fmt::Display>(
    title: &str,
    body: Vec<String>,
    initial: &str,
    secret: bool,
    parse: impl Fn(&str) -> Result<T, E>,
) -> Result<Option<T>, String> {
    let mut problem = None;
    let mut initial = initial.to_owned();
    loop {
        let mut lines = body.clone();
        if let Some(problem) = problem.take() {
            lines.extend([String::new(), problem]);
        }
        let Some(Answer::Text(typed)) = prompt(Question {
            title: title.into(),
            body: lines,
            choices: Vec::new(),
            dismiss: "quit",
            input: Some(Input {
                text: initial.clone(),
                secret,
            }),
            multiple: false,
        })?
        else {
            return Ok(None);
        };
        match parse(&typed) {
            Ok(value) => return Ok(Some(value)),
            Err(error) => {
                problem = Some(error.to_string());
                initial = typed;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateways_are_named_after_their_host() {
        for (url, name) in [
            ("https://api.deepseek.com", "deepseek"),
            ("https://api.anthropic.com", "anthropic"),
            ("https://openrouter.ai/api/v1", "openrouter"),
            ("https://open.bigmodel.cn/api/paas/v4", "bigmodel"),
            ("http://localhost:11434", "localhost"),
            ("http://127.0.0.1:8000/v1", "local"),
        ] {
            assert_eq!(host_name(url), name, "{url}");
        }
        let taken = BTreeMap::from_iter(["deepseek", "deepseek-2"].map(|name| {
            (
                name.to_owned(),
                ProviderConfig {
                    wire: Wire::OpenaiCompletions,
                    base_url: None,
                    api_key: None,
                    api_key_env: None,
                    compat: Default::default(),
                    models: Vec::new(),
                },
            )
        }));
        assert_eq!(unique("deepseek".into(), &taken), "deepseek-3");
    }

    #[test]
    fn token_counts_accept_suffixes() {
        assert_eq!(tokens("200000"), Ok(200_000));
        assert_eq!(tokens("200k"), Ok(200_000));
        assert_eq!(tokens("1M"), Ok(1_000_000));
        assert_eq!(tokens("128_000"), Ok(128_000));
        assert!(tokens("0").is_err() && tokens("lots").is_err() && tokens("").is_err());
    }

    use std::cell::RefCell;
    use std::collections::VecDeque;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    struct RecordedQuestion {
        title: String,
        body: Vec<String>,
        choices: Vec<String>,
        multiple: bool,
    }

    thread_local! {
        static SCRIPT: RefCell<VecDeque<(&'static str, Answer)>> = const { RefCell::new(VecDeque::new()) };
        static ASKED: RefCell<Vec<RecordedQuestion>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn ask(question: &Question) -> std::io::Result<Answer> {
        ASKED.with(|asked| {
            asked.borrow_mut().push(RecordedQuestion {
                title: question.title.clone(),
                body: question.body.clone(),
                choices: question.choices.clone(),
                multiple: question.multiple,
            });
        });
        let (expected_title, answer) = SCRIPT.with(|script| {
            script.borrow_mut().pop_front().unwrap_or_else(|| {
                panic!(
                    "unexpected prompt {:?}: {:?}",
                    question.title, question.body
                )
            })
        });
        assert_eq!(question.title, expected_title, "prompt order mismatch");
        Ok(answer)
    }

    fn script_answers(steps: impl IntoIterator<Item = (&'static str, Answer)>) {
        SCRIPT.with(|script| {
            *script.borrow_mut() = steps.into_iter().collect();
        });
        ASKED.with(|asked| asked.borrow_mut().clear());
    }

    fn take_asked() -> Vec<RecordedQuestion> {
        SCRIPT.with(|script| {
            assert!(
                script.borrow().is_empty(),
                "unconsumed scripted answers remained"
            );
        });
        ASKED.with(|asked| std::mem::take(&mut *asked.borrow_mut()))
    }

    async fn mock_gateway(models: &[&str]) -> MockServer {
        let server = MockServer::start().await;
        let data: Vec<serde_json::Value> = models
            .iter()
            .map(|id| serde_json::json!({ "id": id }))
            .collect();
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": data,
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"}}]}\n\ndata: [DONE]\n\n",
                    ),
            )
            .mount(&server)
            .await;
        server
    }

    fn test_paths(dir: &tempfile::TempDir) -> ConfigPaths {
        let user = dir.path().join("config.toml");
        std::fs::write(&user, "[network]\nno_proxy = \"127.0.0.1,localhost\"\n").unwrap();
        ConfigPaths {
            user,
            project: None,
        }
    }

    async fn run_scripted_setup(
        format_choice: usize,
        url: String,
        key: &str,
        extra_steps: impl IntoIterator<Item = (&'static str, Answer)>,
    ) -> (
        Option<String>,
        Vec<RecordedQuestion>,
        String,
        ProviderConfig,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let mut steps = vec![
            ("Welcome to Tiechui", Answer::Choice(format_choice)),
            ("API address", Answer::Text(url)),
            ("API key", Answer::Choice(0)),
            ("API key", Answer::Text(key.into())),
        ];
        steps.extend(extra_steps);
        script_answers(steps);
        let selected = run(&paths).await.unwrap();
        let asked = take_asked();
        let raw = std::fs::read_to_string(paths.providers()).unwrap();
        let mut loaded = tiechui_config::load_providers(&paths.providers()).unwrap();
        let local = loaded.remove("local").unwrap();
        (selected, asked, raw, local)
    }

    async fn run_custom_setup(
        catalog: &[&str],
        key: &str,
        picks: Vec<usize>,
        extra_steps: impl IntoIterator<Item = (&'static str, Answer)>,
    ) -> (
        Option<String>,
        Vec<RecordedQuestion>,
        String,
        ProviderConfig,
        Box<dyn tiechui_providers::ModelProvider>,
    ) {
        let server = mock_gateway(catalog).await;
        let steps = std::iter::once(("Models", Answer::Choices(picks))).chain(extra_steps);
        let (selected, asked, raw, local) = run_scripted_setup(1, server.uri(), key, steps).await;
        let provider =
            tiechui_providers::from_config("local", &local, &NetworkConfig::default()).unwrap();
        (selected, asked, raw, local, provider)
    }

    fn assert_context_prompt_subject(asked: &[RecordedQuestion], expected_fragment: &str) {
        let ctx_prompt = asked
            .iter()
            .find(|q| q.title == "Context window")
            .expect("Context window must be prompted");
        assert!(
            ctx_prompt.body[0].contains(expected_fragment),
            "{:?}",
            ctx_prompt.body
        );
    }

    #[tokio::test]
    async fn preset_hit_skips_capability_prompts_and_roundtrips_provider_config() {
        let (selected, asked, raw, local, provider) = run_custom_setup(
            &["claude-sonnet-4-5", "deepseek-chat", "gpt-5.4"],
            "sk-preset-test",
            vec![0, 1, 2],
            [],
        )
        .await;
        assert_eq!(selected.as_deref(), Some("local/claude-sonnet-4-5"));

        let titles: Vec<&str> = asked.iter().map(|q| q.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "Welcome to Tiechui",
                "API address",
                "API key",
                "API key",
                "Models"
            ]
        );
        assert_eq!(
            asked[1].body,
            vec![api_address_hint(Wire::OpenaiCompletions)]
        );
        assert!(
            raw.contains("thinking_levels = { minimal = false, max = \"max\" }"),
            "{raw}"
        );
        assert!(
            raw.contains("thinking_levels = { minimal = false, xhigh = \"xhigh\" }"),
            "{raw}"
        );

        for (index, id) in ["claude-sonnet-4-5", "deepseek-chat", "gpt-5.4"]
            .into_iter()
            .enumerate()
        {
            let expected = tiechui_providers::model_preset(id)
                .unwrap()
                .to_model_config(id);
            assert_eq!(local.models[index], expected, "{id}");
            let qualified = ModelId(format!("local/{id}"));
            let caps = provider.capabilities(&qualified);
            assert_eq!(caps.images, expected.images, "{id} images");
            assert_eq!(caps.reasoning, expected.reasoning, "{id} reasoning");
            assert_eq!(
                provider.thinking_levels(&qualified),
                tiechui_providers::offered(&expected),
                "{id} thinking_levels"
            );
        }
    }

    #[tokio::test]
    async fn preset_miss_prompts_shared_capabilities_once() {
        let (selected, asked, _, local, provider) = run_custom_setup(
            &["custom-alpha", "custom-beta"],
            "sk-miss-test",
            vec![0, 1],
            [
                ("Context window", Answer::Text("128k".into())),
                ("Max output", Answer::Text("16k".into())),
                ("Reasoning", Answer::Choice(0)),
            ],
        )
        .await;
        assert_eq!(selected.as_deref(), Some("local/custom-alpha"));
        assert_context_prompt_subject(&asked, "each of the 2 models");

        for (index, id) in ["custom-alpha", "custom-beta"].into_iter().enumerate() {
            assert_eq!(local.models[index].id, id);
            assert_eq!(local.models[index].context_window, 128_000);
            assert_eq!(local.models[index].max_output, 16_000);
            assert!(local.models[index].reasoning);
            assert!(!local.models[index].images);
            assert_eq!(local.models[index].thinking_levels, None);
            assert!(
                !provider
                    .capabilities(&ModelId(format!("local/{id}")))
                    .images
            );
        }
    }

    #[tokio::test]
    async fn mixed_preset_hit_and_miss_prompts_once_for_unmatched_models() {
        let (selected, asked, _, local, provider) = run_custom_setup(
            &["custom-alpha", "custom-zeta", "o3"],
            "sk-mixed-test",
            vec![2, 0, 1],
            [
                ("Context window", Answer::Text("64k".into())),
                ("Max output", Answer::Text("8k".into())),
                ("Reasoning", Answer::Choice(1)),
            ],
        )
        .await;
        assert_eq!(selected.as_deref(), Some("local/o3"));
        assert_context_prompt_subject(&asked, "each of the 2 models");

        let expected_o3 = tiechui_providers::model_preset("o3")
            .unwrap()
            .to_model_config("o3");
        assert_eq!(local.models[0], expected_o3);
        assert_eq!(
            provider.thinking_levels(&ModelId("local/o3".into())),
            tiechui_providers::offered(&expected_o3)
        );
        assert!(provider.capabilities(&ModelId("local/o3".into())).images);

        for (index, id) in [(1, "custom-alpha"), (2, "custom-zeta")] {
            assert_eq!(local.models[index].id, id);
            assert_eq!(local.models[index].context_window, 64_000);
            assert_eq!(local.models[index].max_output, 8_000);
            assert!(!local.models[index].reasoning);
            assert!(!local.models[index].images);
            assert_eq!(local.models[index].thinking_levels, None);
        }
    }

    #[tokio::test]
    async fn google_gemini_setup_lists_probes_and_saves_wire() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1beta/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": [{"name": "models/gemini-2.5-pro"}],
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1beta/models/gemini-2.5-pro:streamGenerateContent"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(
                        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"OK\"}]},\"finishReason\":\"STOP\"}]}\n\n",
                    ),
            )
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        script_answers([
            ("Welcome to Tiechui", Answer::Choice(3)),
            ("API address", Answer::Text(server.uri())),
            ("API key", Answer::Choice(0)),
            ("API key", Answer::Text("gem-key".into())),
            ("Models", Answer::Choices(vec![0])),
        ]);

        let selected = run(&paths).await.unwrap();
        let asked = take_asked();
        assert_eq!(asked[1].body, vec![api_address_hint(Wire::GoogleGemini)]);
        assert_eq!(selected.as_deref(), Some("local/gemini-2.5-pro"));
        let raw = std::fs::read_to_string(paths.providers()).unwrap();
        assert!(raw.contains("wire = \"google-gemini\""), "{raw}");
        let loaded = tiechui_config::load_providers(&paths.providers()).unwrap();
        assert_eq!(loaded["local"].wire, Wire::GoogleGemini);
    }

    async fn mock_gemini_server(models: &[&str]) -> MockServer {
        let server = MockServer::start().await;
        let listed: Vec<serde_json::Value> = models
            .iter()
            .map(|id| serde_json::json!({ "name": format!("models/{id}") }))
            .collect();
        Mock::given(method("GET"))
            .and(path("/v1beta/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": listed,
            })))
            .mount(&server)
            .await;
        for id in models {
            Mock::given(method("POST"))
                .and(path(format!("/v1beta/models/{id}:streamGenerateContent")))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(
                            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"OK\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":2,\"candidatesTokenCount\":1}}\n\n",
                        ),
                )
                .mount(&server)
                .await;
        }
        server
    }

    fn gemini_test_request(model: &str, reasoning: Option<ReasoningLevel>) -> ModelRequest {
        ModelRequest {
            disable_cache: true,
            short_cache: false,
            temporary_tail: 0,
            cache_key: None,
            input_tokens: None,
            model: ModelId(model.into()),
            messages: vec![Message {
                role: Role::User,
                content: vec![Content::Text {
                    text: "Hi".into(),
                    opaque: None,
                }],
                opaque: None,
            }],
            tools: Vec::new(),
            forbid_tools: false,
            max_output: None,
            reasoning,
        }
    }

    #[tokio::test]
    async fn google_gemini_setup_saves_adaptive_thinking_and_roundtrips_real_requests() {
        let server = mock_gemini_server(&["gemini-4-argon", "gemini-2.5-pro"]).await;
        let (selected, _, raw, local) = run_scripted_setup(
            3,
            server.uri(),
            "gem-key",
            [("Models", Answer::Choices(vec![1, 0]))],
        )
        .await;
        assert_eq!(selected.as_deref(), Some("local/gemini-4-argon"));
        assert!(raw.contains("thinking = \"adaptive\""), "{raw}");
        assert!(
            raw.contains("thinking_levels = { off = false, minimal = false }"),
            "{raw}"
        );

        let received = server.received_requests().await.unwrap();
        let probe_body: serde_json::Value =
            serde_json::from_slice(&received.last().unwrap().body).unwrap();
        assert_eq!(
            probe_body["generationConfig"]["thinkingConfig"],
            serde_json::json!({"includeThoughts": true, "thinkingLevel": "LOW"})
        );
        assert!(
            probe_body["generationConfig"]["thinkingConfig"]
                .get("thinkingBudget")
                .is_none()
        );

        assert_eq!(local.models[0].id, "gemini-4-argon");
        assert_eq!(local.models[0].thinking, tiechui_config::Thinking::Adaptive);
        assert_eq!(local.models[1].id, "gemini-2.5-pro");
        assert_eq!(local.models[1].thinking, tiechui_config::Thinking::Budget);

        let provider =
            tiechui_providers::from_config("local", &local, &NetworkConfig::default()).unwrap();
        assert_eq!(
            provider.thinking_levels(&ModelId("local/gemini-4-argon".into())),
            [
                Some(ReasoningLevel::Low),
                Some(ReasoningLevel::Medium),
                Some(ReasoningLevel::High),
            ]
        );
        assert_eq!(
            provider
                .stream(
                    gemini_test_request("local/gemini-4-argon", Some(ReasoningLevel::Minimal)),
                    CancellationToken::new(),
                )
                .await
                .err()
                .unwrap()
                .kind,
            tiechui_providers::ErrorKind::InvalidRequest
        );

        for (model_id, level) in [
            ("local/gemini-4-argon", Some(ReasoningLevel::Medium)),
            ("local/gemini-4-argon", None),
            ("local/gemini-2.5-pro", None),
        ] {
            let _ = provider
                .stream(
                    gemini_test_request(model_id, level),
                    CancellationToken::new(),
                )
                .await
                .unwrap()
                .collect::<Vec<_>>()
                .await;
        }

        let all_requests = server.received_requests().await.unwrap();
        let posts: Vec<serde_json::Value> = all_requests
            .iter()
            .filter(|req| req.method == wiremock::http::Method::POST)
            .map(|req| serde_json::from_slice(&req.body).unwrap())
            .collect();
        assert_eq!(posts.len(), 4);
        assert_eq!(
            posts[1]["generationConfig"]["thinkingConfig"],
            serde_json::json!({"includeThoughts": true, "thinkingLevel": "MEDIUM"})
        );
        assert!(
            posts[1]["generationConfig"]["thinkingConfig"]
                .get("thinkingBudget")
                .is_none()
        );
        assert!(posts[2]["generationConfig"].get("thinkingConfig").is_none());
        assert!(posts[3]["generationConfig"].get("thinkingConfig").is_none());
    }

    #[tokio::test]
    async fn google_gemini_setup_manual_gemini_4_gets_adaptive_thinking() {
        let server = mock_gemini_server(&["gemini-4-custom"]).await;
        let (selected, _, raw, local) = run_scripted_setup(
            3,
            server.uri(),
            "gem-key",
            [
                ("Models", Answer::Choices(vec![0])),
                ("Context window", Answer::Text("1m".into())),
                ("Max output", Answer::Text("64k".into())),
                ("Reasoning", Answer::Choice(0)),
            ],
        )
        .await;
        assert_eq!(selected.as_deref(), Some("local/gemini-4-custom"));
        assert!(raw.contains("thinking = \"adaptive\""), "{raw}");
        assert_eq!(local.models[0].thinking, tiechui_config::Thinking::Adaptive);
        assert_eq!(
            tiechui_providers::offered(&local.models[0]),
            [
                Some(ReasoningLevel::Low),
                Some(ReasoningLevel::Medium),
                Some(ReasoningLevel::High),
            ]
        );
    }

    #[tokio::test]
    async fn google_gemini_setup_exact_hash_restricts_to_bound_or_single_model() {
        let server = mock_gemini_server(&["gemini-2.5-flash", "gemini-2.5-pro"]).await;
        let bound_url = format!(
            "{}/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse#",
            server.uri()
        );
        let (selected, asked, _, _) =
            run_scripted_setup(3, bound_url, "gem-key", [("Models", Answer::Choice(0))]).await;
        assert_eq!(selected.as_deref(), Some("local/gemini-2.5-pro"));
        let model_q = asked.iter().find(|q| q.title == "Models").unwrap();
        assert_eq!(model_q.choices, ["gemini-2.5-pro"]);
        assert!(!model_q.multiple);

        let exact_models_url = format!("{}/v1beta/models#", server.uri());
        let (selected2, asked2, _, _) = run_scripted_setup(
            3,
            exact_models_url,
            "gem-key",
            [
                ("Models", Answer::Choice(0)),
                ("The check failed", Answer::Choice(0)),
            ],
        )
        .await;
        assert_eq!(selected2.as_deref(), Some("local/gemini-2.5-flash"));
        let model_q2 = asked2.iter().find(|q| q.title == "Models").unwrap();
        assert!(!model_q2.multiple);
    }
}
