//! Slash commands: the TUI's built-ins and those modules contribute, with the `/` menu.

use std::cmp::Reverse;
use std::ops::Range;

use ratatui_core::text::{Line, Span};
use tiechui_protocol::{CommandInfo, CommandKind, ModelInfo, ThinkingLevel};

use crate::command_usage::CommandUsage;
use crate::completion::{self, Row};
use crate::status::thinking_name;
use crate::theme::Theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    Model,
    Thinking,
    New,
    Resume,
    Reload,
    Help,
    Statusline,
    Theme,
    Trust,
    Quit,
    Retry,
    Queue,
    Compact,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Builtin(Builtin),
    /// Run by the session through `Op::RunCommand`.
    Module,
}

#[derive(Debug, Clone)]
pub struct Command {
    pub info: CommandInfo,
    pub action: Action,
}

fn builtin(name: &str, description: &str, hint: Option<&str>, which: Builtin) -> Command {
    Command {
        info: CommandInfo {
            name: name.into(),
            description: description.into(),
            argument_hint: hint.map(str::to_owned),
            kind: Default::default(),
        },
        action: Action::Builtin(which),
    }
}

/// Built-ins first; a module command never shadows one.
pub fn catalog(modules: &[CommandInfo]) -> Vec<Command> {
    let mut commands = vec![
        builtin(
            "model",
            "Switch the model",
            Some("provider/model"),
            Builtin::Model,
        ),
        builtin(
            "thinking",
            "Set the thinking level",
            Some("level"),
            Builtin::Thinking,
        ),
        builtin("new", "Start a new session", None, Builtin::New),
        builtin(
            "resume",
            "Resume a different session",
            None,
            Builtin::Resume,
        ),
        builtin(
            "reload",
            "Reload configuration, context files, skills, MCP servers and hooks",
            None,
            Builtin::Reload,
        ),
        builtin(
            "statusline",
            "Configure the status line",
            None,
            Builtin::Statusline,
        ),
        builtin(
            "trust",
            "Save project trust decision for future sessions",
            Some("allow | deny"),
            Builtin::Trust,
        ),
        builtin("theme", "Select syntax theme", None, Builtin::Theme),
        builtin("help", "Show commands and shortcuts", None, Builtin::Help),
        builtin("quit", "Quit Tiechui", None, Builtin::Quit),
        builtin("retry", "Retry the failed request", None, Builtin::Retry),
        builtin(
            "queue",
            "Resume the paused input queue",
            Some("resume"),
            Builtin::Queue,
        ),
        builtin(
            "compact",
            "Compact conversation context",
            Some("instructions"),
            Builtin::Compact,
        ),
    ];
    for info in modules {
        if !commands.iter().any(|c| c.info.name == info.name) {
            commands.push(Command {
                info: info.clone(),
                action: Action::Module,
            });
        }
    }
    commands
}

/// `/name arguments` for a known command; anything else is an ordinary message, so a
/// prompt that starts with a path still reaches the model.
pub fn parse<'a>(commands: &'a [Command], text: &'a str) -> Option<(&'a Command, &'a str)> {
    let rest = text.trim_start().strip_prefix('/')?;
    let (name, arguments) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    commands
        .iter()
        .find(|command| command.info.name == name)
        .map(|command| (command, arguments))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Availability {
    pub thinking: bool,
    pub retry: bool,
    pub queue_paused: bool,
}

impl Availability {
    pub fn allows(&self, command: &Command) -> bool {
        match command.action {
            Action::Builtin(Builtin::Thinking) => self.thinking,
            Action::Builtin(Builtin::Retry) => self.retry,
            Action::Builtin(Builtin::Queue) => self.queue_paused,
            _ => true,
        }
    }
}

pub fn supports_thinking(levels: Option<&[ThinkingLevel]>) -> bool {
    levels.is_some_and(|levels| levels.iter().any(|level| *level != ThinkingLevel::Off))
}

/// Prefix matches in catalog order, then other subsequence matches.
pub fn search(commands: &[Command], query: &str) -> Vec<usize> {
    search_ranked(commands, query, &CommandUsage::default())
}

pub fn search_available(
    commands: &[Command],
    query: &str,
    usage: &CommandUsage,
    availability: Availability,
) -> Vec<usize> {
    search_ranked(commands, query, usage)
        .into_iter()
        .filter(|&index| availability.allows(&commands[index]))
        .collect()
}

/// Ranks exact matches first, then prefix, subsequence, and description tiers,
/// ordering each tier by recency-weighted MRU score with catalog order breaking ties.
pub fn search_ranked(commands: &[Command], query: &str, usage: &CommandUsage) -> Vec<usize> {
    let query = query.to_lowercase();
    let subsequence = |name: &str| {
        let mut rest = name.chars();
        query.chars().all(|c| rest.any(|n| n == c))
    };
    let mut descriptions = Vec::new();
    let (mut prefix, mut other): (Vec<usize>, Vec<usize>) = (Vec::new(), Vec::new());
    for (index, command) in commands.iter().enumerate() {
        let name = command.info.name.to_lowercase();
        if name.starts_with(&query) {
            prefix.push(index);
        } else if subsequence(&name) {
            other.push(index);
        } else if command.info.description.to_lowercase().contains(&query) {
            descriptions.push(index);
        }
    }
    prefix.sort_by_key(|index| {
        let name = &commands[*index].info.name;
        (name.to_lowercase() != query, Reverse(usage.score(name)))
    });
    other.sort_by_key(|index| Reverse(usage.score(&commands[*index].info.name)));
    descriptions.sort_by_key(|index| Reverse(usage.score(&commands[*index].info.name)));
    prefix.extend(other);
    prefix.extend(descriptions);
    prefix
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgumentChoice {
    pub value: String,
    pub description: String,
    pub indices: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgumentCompletion {
    pub command: String,
    pub range: Range<usize>,
    pub choices: Vec<ArgumentChoice>,
}

const STATIC_ARGUMENT_CHOICES: &[(&str, &[(&str, &str)])] = &[
    (
        "permissions",
        &[
            ("rules", "Ask about anything the rules do not allow"),
            (
                "auto",
                "Allow workspace edits; the model reviews other asks",
            ),
            ("yolo", "Approve everything except explicit denies"),
            ("show", "Show effective rules and recent decisions"),
        ],
    ),
    (
        "trust",
        &[
            ("allow", "Trust this project directory"),
            ("deny", "Deny project configuration in this directory"),
        ],
    ),
    (
        "context",
        &[
            ("system", "Inspect system prompt context"),
            ("tools", "Inspect registered tool definitions"),
            ("injections", "Inspect injected context references"),
            ("messages", "Inspect conversation messages"),
            ("cache", "Inspect prompt cache breakdown"),
        ],
    ),
    (
        "goal",
        &[
            ("edit", "Edit the current goal objective"),
            ("pause", "Pause the active goal"),
            ("resume", "Resume a paused goal"),
            ("clear", "Clear the current goal"),
        ],
    ),
    ("queue", &[("resume", "Resume sending queued messages")]),
    (
        "shells",
        &[
            ("output", "Show output for a shell task"),
            ("background", "Move a running shell task to the background"),
            ("stop", "Stop a running shell task"),
        ],
    ),
    (
        "subagents",
        &[
            ("background", "Move a running subagent to the background"),
            ("stop", "Stop a running subagent"),
        ],
    ),
    (
        "rewind",
        &[("detach", "Detach refilled images from the draft")],
    ),
    ("btw", &[("model", "Switch the side conversation model")]),
];

fn static_argument_choices(command: &str) -> &'static [(&'static str, &'static str)] {
    STATIC_ARGUMENT_CHOICES
        .iter()
        .find_map(|(name, choices)| (*name == command).then_some(*choices))
        .unwrap_or(&[])
}

fn thinking_description(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "No reasoning",
        ThinkingLevel::Minimal => "~1k tokens",
        ThinkingLevel::Low => "~2k tokens",
        ThinkingLevel::Medium => "~8k tokens",
        ThinkingLevel::High => "~16k tokens",
        ThinkingLevel::Xhigh => "~32k tokens",
        ThinkingLevel::Max => "Maximum reasoning",
    }
}

fn filter_prefix_choices(
    items: impl IntoIterator<Item = (String, String)>,
    prefix: &str,
) -> Vec<ArgumentChoice> {
    let prefix_lower = prefix.to_ascii_lowercase();
    let prefix_chars = prefix.chars().count();
    items
        .into_iter()
        .filter(|(value, _)| value.to_ascii_lowercase().starts_with(&prefix_lower))
        .map(|(value, description)| ArgumentChoice {
            value,
            description,
            indices: (0..prefix_chars).collect(),
        })
        .collect()
}

fn filter_model_choices(models: &[ModelInfo], prefix: &str) -> Vec<ArgumentChoice> {
    let prefix_lower = prefix.to_ascii_lowercase();
    let prefix_chars = prefix.chars().count();
    let mut full_matches = Vec::new();
    let mut id_matches = Vec::new();
    for model in models {
        let full = format!("{}/{}", model.provider, model.id);
        let description = model.provider.clone();
        if full.to_ascii_lowercase().starts_with(&prefix_lower) {
            full_matches.push(ArgumentChoice {
                value: full,
                description,
                indices: (0..prefix_chars).collect(),
            });
        } else if model.id.to_ascii_lowercase().starts_with(&prefix_lower) {
            let offset = model.provider.chars().count() + 1;
            id_matches.push(ArgumentChoice {
                value: full,
                description,
                indices: (offset..offset + prefix_chars).collect(),
            });
        }
    }
    full_matches.extend(id_matches);
    full_matches
}

fn token_span_at(text: &str, from: usize, cursor: usize) -> Option<(Range<usize>, &str)> {
    let ws = text[from..]
        .bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count();
    let start = from + ws;
    if cursor < start {
        return None;
    }
    let end = start
        + text[start..]
            .find(char::is_whitespace)
            .unwrap_or(text.len() - start);
    (cursor <= end).then(|| (start..end, &text[start..cursor]))
}

fn resolve_argument_choices(
    command: &str,
    subcommand: Option<&str>,
    prefix: &str,
    models: &[ModelInfo],
    thinking_levels: Option<&[ThinkingLevel]>,
) -> Vec<ArgumentChoice> {
    if command == "model" || (command == "btw" && subcommand == Some("model")) {
        return filter_model_choices(models, prefix);
    }
    if subcommand.is_some() {
        return Vec::new();
    }
    if command == "thinking" {
        if !supports_thinking(thinking_levels) {
            return Vec::new();
        }
        let levels = thinking_levels.unwrap_or(&[]);
        let items = levels.iter().map(|&level| {
            (
                thinking_name(level).to_owned(),
                thinking_description(level).to_owned(),
            )
        });
        return filter_prefix_choices(items, prefix);
    }
    let items = static_argument_choices(command)
        .iter()
        .map(|(value, description)| ((*value).to_owned(), (*description).to_owned()));
    filter_prefix_choices(items, prefix)
}

fn second_argument_span(
    text: &str,
    after_name: usize,
    cursor: usize,
) -> Option<(Range<usize>, &str, &str)> {
    let first_ws = text[after_name..]
        .bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count();
    let first_start = after_name + first_ws;
    let first_end = first_start
        + text[first_start..]
            .find(char::is_whitespace)
            .unwrap_or(text.len() - first_start);
    let (range, prefix) = token_span_at(text, first_end, cursor)?;
    Some((range, prefix, &text[first_start..first_end]))
}

fn parse_argument_target(
    text: &str,
    cursor: usize,
) -> Option<(&str, Range<usize>, &str, Option<&str>)> {
    if !text.is_char_boundary(cursor) || text[..cursor].contains('\n') {
        return None;
    }
    let trimmed = text.trim_start_matches([' ', '\t']);
    let lead = text.len() - trimmed.len();
    let (name, _) = trimmed.strip_prefix('/')?.split_once([' ', '\t'])?;
    let after_name = lead + 1 + name.len();
    if cursor <= after_name {
        return None;
    }
    if let Some((range, prefix)) = token_span_at(text, after_name, cursor) {
        Some((name, range, prefix, None))
    } else {
        let (range, prefix, first) = second_argument_span(text, after_name, cursor)?;
        Some((name, range, prefix, Some(first)))
    }
}

pub fn argument_completion(
    commands: &[Command],
    text: &str,
    cursor: usize,
    models: &[ModelInfo],
    thinking_levels: Option<&[ThinkingLevel]>,
) -> Option<ArgumentCompletion> {
    let (name, range, prefix, subcommand) = parse_argument_target(text, cursor)?;
    if !commands.iter().any(|c| c.info.name == name) {
        return None;
    }
    let choices = resolve_argument_choices(name, subcommand, prefix, models, thinking_levels);
    (!choices.is_empty()).then(|| ArgumentCompletion {
        command: name.to_owned(),
        range,
        choices,
    })
}

pub fn argument_popup(
    completion: &ArgumentCompletion,
    selected: usize,
    width: usize,
    height: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let rows: Vec<Row> = completion
        .choices
        .iter()
        .map(|choice| Row {
            label: choice.value.clone(),
            description: choice.description.clone(),
            source: format!("/{}", completion.command),
            indices: choice.indices.clone(),
        })
        .collect();
    let status = format!("{} matches", rows.len());
    completion::popup(
        vec![Span::styled(
            format!("/{} arguments", completion.command),
            theme.dim,
        )],
        &rows,
        selected,
        &status,
        width,
        height,
        theme,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn popup(
    commands: &[Command],
    matches: &[usize],
    selected: usize,
    query: &str,
    current_model: Option<&ModelInfo>,
    width: usize,
    height: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let rows = matches
        .iter()
        .map(|index| {
            let command = &commands[*index];
            let description = match (
                command.action == Action::Builtin(Builtin::Model),
                current_model,
            ) {
                (true, Some(model)) => format!("{} · {}", model.id, command.info.description),
                _ => command.info.description.clone(),
            };
            Row {
                label: format!(
                    "/{}{}",
                    command.info.name,
                    command
                        .info
                        .argument_hint
                        .as_ref()
                        .map_or(String::new(), |hint| format!(" [{hint}]"))
                ),
                description,
                source: match (command.info.kind, &command.action) {
                    (CommandKind::Skill, _) => "skill",
                    (CommandKind::Command, Action::Builtin(_)) => "built-in",
                    (CommandKind::Command, Action::Module) => "module",
                }
                .into(),
                indices: {
                    let mut query = query.chars().flat_map(char::to_lowercase).peekable();
                    command
                        .info
                        .name
                        .chars()
                        .enumerate()
                        .filter_map(|(at, ch)| {
                            if query
                                .peek()
                                .is_some_and(|q| ch.to_lowercase().any(|c| c == *q))
                            {
                                query.next();
                                Some(at + 1)
                            } else {
                                None
                            }
                        })
                        .collect()
                },
            }
        })
        .collect::<Vec<_>>();
    let status = if rows.is_empty() {
        "No matching commands".into()
    } else {
        format!("{} matches", rows.len())
    };
    completion::popup(
        vec![Span::styled("Commands", theme.dim)],
        &rows,
        selected,
        &status,
        width,
        height,
        theme,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module(name: &str) -> CommandInfo {
        CommandInfo {
            name: name.into(),
            description: String::new(),
            argument_hint: None,
            kind: Default::default(),
        }
    }

    #[test]
    fn modules_cannot_shadow_builtins_and_paths_are_not_commands() {
        let commands = catalog(&[module("mcp"), module("quit"), module("status")]);
        assert_eq!(
            commands
                .iter()
                .filter(|c| c.info.name == "quit")
                .map(|c| &c.action)
                .collect::<Vec<_>>(),
            [&Action::Builtin(Builtin::Quit)]
        );
        let (command, arguments) = parse(&commands, " /trust  allow ").unwrap();
        assert_eq!(
            (command.info.name.as_str(), arguments),
            ("trust", " allow ")
        );
        assert_eq!(parse(&commands, "/mcp").unwrap().0.action, Action::Module);
        assert!(parse(&commands, "/tmp/build.log is empty").is_none());
        assert!(parse(&commands, "please /quit").is_none());
        let names = |query| {
            search(&commands, query)
                .into_iter()
                .map(|i| commands[i].info.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names("q")[0], "quit");
        assert_eq!(names("failed request"), ["retry"]);
        assert_eq!(names("s")[0], "statusline");
        assert_eq!(names("status")[0], "status");
        assert!(names("mp").contains(&"mcp".to_owned()));
    }

    #[test]
    fn ranked_search_promotes_mru_commands_while_keeping_exact_match_first() {
        let commands = catalog(&[module("status"), module("permissions")]);
        let mut usage = crate::command_usage::CommandUsage::default();
        usage.record("status");
        usage.record("status");

        let ranked_all: Vec<_> = search_ranked(&commands, "", &usage)
            .into_iter()
            .map(|i| commands[i].info.name.as_str())
            .collect();
        assert_eq!(ranked_all[0], "status");

        let ranked_s: Vec<_> = search_ranked(&commands, "s", &usage)
            .into_iter()
            .map(|i| commands[i].info.name.as_str())
            .collect();
        assert_eq!(ranked_s[0], "status");

        let ranked_exact: Vec<_> = search_ranked(&commands, "statusline", &usage)
            .into_iter()
            .map(|i| commands[i].info.name.as_str())
            .collect();
        assert_eq!(ranked_exact[0], "statusline");
    }

    #[test]
    fn completes_first_and_named_arguments_for_all_supported_commands() {
        use tiechui_protocol::{ModelInfo, ThinkingLevel};

        let commands = catalog(&[
            module("permissions"),
            module("context"),
            module("goal"),
            module("shells"),
            module("btw"),
        ]);
        let models = vec![
            ModelInfo {
                provider: "fixture".into(),
                id: "alpha".into(),
                context_window: 10_000,
                reasoning: true,
                runtime_options: None,
                thinking_levels: vec![
                    ThinkingLevel::Off,
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                ],
            },
            ModelInfo {
                provider: "fixture".into(),
                id: "beta".into(),
                context_window: 10_000,
                reasoning: false,
                runtime_options: None,
                thinking_levels: vec![ThinkingLevel::Off],
            },
        ];
        let levels = [
            ThinkingLevel::Off,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
        ];

        let values = |text: &str| {
            argument_completion(&commands, text, text.len(), &models, Some(&levels))
                .map(|c| c.choices.into_iter().map(|ch| ch.value).collect::<Vec<_>>())
        };

        assert_eq!(
            values("/permissions "),
            Some(vec![
                "rules".into(),
                "auto".into(),
                "yolo".into(),
                "show".into()
            ])
        );
        assert_eq!(values("/permissions y"), Some(vec!["yolo".into()]));
        assert_eq!(values("/thinking h"), Some(vec!["high".into()]));
        assert_eq!(values("/thinking H"), Some(vec!["high".into()]));
        assert_eq!(
            values("/model "),
            Some(vec!["fixture/alpha".into(), "fixture/beta".into()])
        );
        assert_eq!(values("/model b"), Some(vec!["fixture/beta".into()]));
        assert_eq!(
            values("/model fixture/a"),
            Some(vec!["fixture/alpha".into()])
        );
        assert_eq!(values("/trust "), Some(vec!["allow".into(), "deny".into()]));
        assert_eq!(values("/trust d"), Some(vec!["deny".into()]));
        assert_eq!(
            values("/context "),
            Some(vec![
                "system".into(),
                "tools".into(),
                "injections".into(),
                "messages".into(),
                "cache".into()
            ])
        );
        assert_eq!(values("/context c"), Some(vec!["cache".into()]));
        assert_eq!(
            values("/goal "),
            Some(vec![
                "edit".into(),
                "pause".into(),
                "resume".into(),
                "clear".into()
            ])
        );
        assert_eq!(values("/goal p"), Some(vec!["pause".into()]));
        assert_eq!(values("/queue "), Some(vec!["resume".into()]));
        assert_eq!(values("/queue r"), Some(vec!["resume".into()]));
        assert_eq!(values("/queue resume extra"), None);
        assert_eq!(
            values("/shells "),
            Some(vec!["output".into(), "background".into(), "stop".into()])
        );
        assert_eq!(values("/shells s"), Some(vec!["stop".into()]));
        assert_eq!(values("/btw model b"), Some(vec!["fixture/beta".into()]));
        assert_eq!(values("/thinking zzz"), None);
        assert_eq!(values("/goal edit something"), None);
        assert_eq!(values("/unknown a"), None);

        assert_eq!(
            argument_completion(
                &commands,
                "/thinking ",
                "/thinking ".len(),
                &models,
                Some(&[ThinkingLevel::Off]),
            ),
            None
        );
        assert_eq!(
            argument_completion(&commands, "/thinking ", "/thinking ".len(), &models, None),
            None
        );
    }

    #[test]
    fn availability_gates_thinking_and_retry() {
        let commands = catalog(&[]);
        let usage = CommandUsage::default();
        let names = |query, availability| {
            search_available(&commands, query, &usage, availability)
                .into_iter()
                .map(|index| commands[index].info.name.as_str())
                .collect::<Vec<_>>()
        };

        assert!(!supports_thinking(None));
        assert!(!supports_thinking(Some(&[])));
        assert!(!supports_thinking(Some(&[ThinkingLevel::Off])));
        assert!(supports_thinking(Some(&[
            ThinkingLevel::Off,
            ThinkingLevel::High
        ])));
        assert!(supports_thinking(Some(&[ThinkingLevel::Low])));

        let restricted = Availability {
            thinking: false,
            retry: false,
            queue_paused: false,
        };
        assert!(!names("", restricted).contains(&"thinking"));
        assert!(!names("", restricted).contains(&"retry"));
        assert!(!names("", restricted).contains(&"queue"));
        assert!(names("think", restricted).is_empty());
        assert!(names("retry", restricted).is_empty());
        assert!(names("queue", restricted).is_empty());

        let enabled = Availability {
            thinking: true,
            retry: true,
            queue_paused: true,
        };
        assert!(names("think", enabled).contains(&"thinking"));
        assert!(names("retry", enabled).contains(&"retry"));
        assert!(names("queue", enabled).contains(&"queue"));
    }

    #[test]
    fn popup_labels_external_skills_from_command_kind() {
        use crate::palette::ColorLevel;
        let commands = catalog(&[
            CommandInfo {
                name: "review".into(),
                description: "Review a PR".into(),
                argument_hint: None,
                kind: CommandKind::Skill,
            },
            module("status"),
        ]);
        let theme = Theme::fixture(ColorLevel::TrueColor, false);
        let render_query = |query: &str, current: Option<&ModelInfo>| -> String {
            let matches = search(&commands, query);
            popup(&commands, &matches, 0, query, current, 80, 20, &theme)
                .into_iter()
                .map(|line| {
                    line.spans
                        .into_iter()
                        .map(|span| span.content.into_owned())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let review_line = render_query("review", None)
            .lines()
            .find(|line| line.contains("/review"))
            .expect("review line")
            .to_owned();
        assert!(review_line.contains("skill"), "{review_line}");
        assert!(!review_line.contains("module"), "{review_line}");
        let status_line = render_query("status", None)
            .lines()
            .find(|line| line.contains("/status "))
            .expect("status line")
            .to_owned();
        assert!(status_line.contains("module"), "{status_line}");
        let model_line = render_query("model", None)
            .lines()
            .find(|line| line.contains("/model"))
            .expect("model line")
            .to_owned();
        assert!(model_line.contains("built-in"), "{model_line}");
        assert!(model_line.contains("Switch the model"), "{model_line}");

        let active = ModelInfo {
            provider: "openai".into(),
            id: "gpt-6.3-astra".into(),
            context_window: 200_000,
            reasoning: true,
            runtime_options: None,
            thinking_levels: vec![ThinkingLevel::Off, ThinkingLevel::High],
        };
        let model_with_active = render_query("model", Some(&active))
            .lines()
            .find(|line| line.contains("/model"))
            .expect("model line with active model")
            .to_owned();
        assert!(
            model_with_active.contains("gpt-6.3-astra · Switch the model"),
            "{model_with_active}"
        );
    }
}
