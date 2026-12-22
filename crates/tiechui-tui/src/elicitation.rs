//! The MCP elicitation prompt: a form of text, boolean and single-choice fields, or
//! actions alone when the server asks for nothing or for fields the form cannot edit.

use std::collections::HashSet;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_core::style::{Modifier, Style};
use ratatui_core::text::{Line, Span};
use serde_json::{Map, Value};
use tiechui_protocol::ApprovalDecision;

use crate::prompt::{Input, Outcome, choice};
use crate::status_picker::surface;
use crate::theme::Theme;
use crate::wrap;

enum Kind {
    Text(Input),
    Select {
        options: Vec<(String, Value)>,
        cursor: usize,
        /// The chosen option; a schema default counts as chosen.
        chosen: Option<usize>,
    },
}

struct Field {
    id: String,
    label: String,
    prompt: String,
    required: bool,
    kind: Kind,
}

impl Field {
    fn value(&self) -> Option<Value> {
        match &self.kind {
            Kind::Text(input) if !input.text().trim().is_empty() => {
                Some(Value::String(input.text().to_owned()))
            }
            Kind::Text(_) => None,
            Kind::Select {
                options, chosen, ..
            } => chosen.map(|index| options[index].1.clone()),
        }
    }
}

enum Mode {
    Actions {
        choices: Vec<(&'static str, &'static str, ApprovalDecision)>,
        selected: usize,
    },
    Form {
        fields: Vec<Field>,
        current: usize,
    },
}

pub struct Elicitation {
    server: String,
    message: String,
    mode: Mode,
    error: Option<&'static str>,
}

fn accept() -> ApprovalDecision {
    ApprovalDecision::Accept { content: None }
}

impl Elicitation {
    pub fn new(server: &str, request: &Value) -> Self {
        let schema = &request["requestedSchema"];
        let empty = schema.is_null()
            || (schema["type"] == "object"
                && schema["properties"].as_object().is_some_and(Map::is_empty));
        let mode = match fields(schema).filter(|_| !empty) {
            Some(fields) => Mode::Form { fields, current: 0 },
            None if empty => Mode::Actions {
                choices: vec![
                    ("Allow", "Allow this request and continue", accept()),
                    (
                        "Deny",
                        "Decline this request and continue",
                        ApprovalDecision::Decline,
                    ),
                    ("Cancel", "Cancel this request", ApprovalDecision::Cancel),
                ],
                selected: 0,
            },
            None => Mode::Actions {
                choices: vec![
                    ("Yes, provide the requested info", "", accept()),
                    ("No, but continue without it", "", ApprovalDecision::Decline),
                    ("Cancel this request", "", ApprovalDecision::Cancel),
                ],
                selected: 0,
            },
        };
        Self {
            server: server.to_owned(),
            message: request["message"].as_str().unwrap_or_default().to_owned(),
            mode,
            error: None,
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc || (key.code == KeyCode::Char('c') && control) {
            return Outcome::Answer(ApprovalDecision::Cancel);
        }
        match &mut self.mode {
            Mode::Actions { choices, selected } => actions_key(choices, selected, key),
            Mode::Form { .. } => self.form_key(key, control),
        }
    }

    fn form_key(&mut self, key: KeyEvent, control: bool) -> Outcome {
        let Mode::Form { fields, current } = &mut self.mode else {
            return Outcome::Open;
        };
        let count = fields.len();
        let mut step = match &mut fields[*current].kind {
            Kind::Select {
                options,
                cursor,
                chosen,
            } => select_field_key(options, cursor, chosen, key),
            Kind::Text(input) => text_field_key(input, key, control),
        };
        if let Some(nav) = form_nav_step(key, *current, count) {
            match nav {
                FormNav::Step(next) => step = Some(next),
                FormNav::Submit => return self.submit(),
            }
        }
        if let Some(next) = step {
            *current = if next {
                (*current + 1).min(count - 1)
            } else {
                current.saturating_sub(1)
            };
            self.error = None;
        }
        Outcome::Open
    }

    fn submit(&mut self) -> Outcome {
        let Mode::Form { fields, current } = &mut self.mode else {
            return Outcome::Open;
        };
        if let Some(missing) = fields
            .iter()
            .position(|field| field.required && field.value().is_none())
        {
            self.error = Some("Answer required fields before submitting.");
            *current = missing;
            return Outcome::Open;
        }
        let content: Map<String, Value> = fields
            .iter()
            .filter_map(|field| field.value().map(|value| (field.id.clone(), value)))
            .collect();
        Outcome::Answer(ApprovalDecision::Accept {
            content: Some(Value::Object(content)),
        })
    }

    pub fn paste(&mut self, text: &str) {
        if let Mode::Form { fields, current } = &mut self.mode
            && let Kind::Text(input) = &mut fields[*current].kind
        {
            input.paste(text);
        }
    }

    pub fn render(
        &mut self,
        width: usize,
        height: usize,
        theme: &Theme,
    ) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
        let body = width.saturating_sub(2).max(1);
        let indent = [Span::raw("  ")];
        let mut rows = vec![Line::default()];
        rows.extend(wrap::wrap(
            &[
                Span::raw("Server: "),
                Span::styled(
                    self.server.clone(),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
            ],
            body,
            &indent,
            &indent,
        ));
        if !self.message.trim().is_empty() {
            rows.push(Line::default());
            rows.extend(wrapped_text(&self.message, Style::default(), body));
        }
        rows.push(Line::default());
        let (cursor, tips) = match &self.mode {
            Mode::Actions { choices, selected } => {
                render_actions(choices, *selected, body, theme, &mut rows);
                (None, vec!["enter to submit", "esc to cancel"])
            }
            Mode::Form { fields, current } => render_form(fields, *current, body, theme, &mut rows),
        };
        rows.push(Line::default());
        if let Some(error) = self.error {
            rows.extend(wrapped_text(
                error,
                theme.accent.add_modifier(Modifier::BOLD),
                body,
            ));
        }
        rows.extend(wrapped_text(&tips.join(" | "), theme.dim, body));
        // The answer and the keys stay visible: the message gives way first.
        let skip = rows.len().saturating_sub(height.max(1));
        let rows = rows
            .into_iter()
            .skip(skip)
            .map(|line| surface(line, width, theme))
            .collect();
        (
            rows,
            cursor
                .filter(|(row, _)| *row >= skip)
                .map(|(row, column)| (row - skip, column)),
        )
    }
}

enum FormNav {
    Step(bool),
    Submit,
}

fn actions_key(
    choices: &[(&'static str, &'static str, ApprovalDecision)],
    selected: &mut usize,
    key: KeyEvent,
) -> Outcome {
    let count = choices.len();
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => *selected = (*selected + count - 1) % count,
        KeyCode::Down | KeyCode::Char('j') => *selected = (*selected + 1) % count,
        KeyCode::Char(digit @ '1'..='9') if (digit as usize - '1' as usize) < count => {
            return Outcome::Answer(choices[digit as usize - '1' as usize].2.clone());
        }
        KeyCode::Enter => return Outcome::Answer(choices[*selected].2.clone()),
        _ => {}
    }
    Outcome::Open
}

fn select_field_key(
    options: &[(String, Value)],
    cursor: &mut usize,
    chosen: &mut Option<usize>,
    key: KeyEvent,
) -> Option<bool> {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            *cursor = (*cursor + options.len() - 1) % options.len();
        }
        KeyCode::Down | KeyCode::Char('j') => {
            *cursor = (*cursor + 1) % options.len();
        }
        KeyCode::Char(digit @ '1'..='9') if (digit as usize - '1' as usize) < options.len() => {
            *cursor = digit as usize - '1' as usize;
            *chosen = Some(*cursor);
        }
        KeyCode::Char(' ') | KeyCode::Enter => *chosen = Some(*cursor),
        KeyCode::Backspace | KeyCode::Delete => *chosen = None,
        KeyCode::Left | KeyCode::Char('h') => return Some(false),
        KeyCode::Right | KeyCode::Char('l') => return Some(true),
        _ => {}
    }
    None
}

fn text_field_key(input: &mut Input, key: KeyEvent, control: bool) -> Option<bool> {
    match key.code {
        KeyCode::Char('p') if control => Some(false),
        KeyCode::Char('n') if control => Some(true),
        _ => {
            input.key(&key);
            None
        }
    }
}

fn form_nav_step(key: KeyEvent, current: usize, count: usize) -> Option<FormNav> {
    match key.code {
        KeyCode::PageUp | KeyCode::BackTab => Some(FormNav::Step(false)),
        KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => Some(FormNav::Step(false)),
        KeyCode::PageDown | KeyCode::Tab => Some(FormNav::Step(true)),
        KeyCode::Enter if current + 1 < count => Some(FormNav::Step(true)),
        KeyCode::Enter => Some(FormNav::Submit),
        _ => None,
    }
}

fn wrapped_text(text: &str, style: Style, body: usize) -> Vec<Line<'static>> {
    let indent = [Span::raw("  ")];
    text.split('\n')
        .flat_map(|line| {
            wrap::wrap(
                &[Span::styled(line.to_owned(), style)],
                body,
                &indent,
                &indent,
            )
        })
        .collect()
}

fn render_actions(
    choices: &[(&'static str, &'static str, ApprovalDecision)],
    selected: usize,
    body: usize,
    theme: &Theme,
    rows: &mut Vec<Line<'static>>,
) {
    for (index, (label, detail, _)) in choices.iter().enumerate() {
        let detail = (!detail.is_empty()).then_some(*detail);
        rows.extend(choice(index, label, detail, index == selected, body, theme));
    }
}

fn form_tips(field: &Field, current: usize, count: usize) -> Vec<&'static str> {
    let last = current + 1 == count;
    let mut tips = vec![match (count, last) {
        (1, _) => "enter to submit",
        (_, true) => "enter to submit all",
        _ => "enter to submit answer",
    }];
    if count > 1 {
        tips.push(match field.kind {
            Kind::Select { .. } => "tab/shift+tab or ←/→ to navigate fields",
            Kind::Text(_) => "tab/shift+tab or ctrl+p/n change field",
        });
    }
    tips.push("esc to cancel");
    tips
}

fn render_form(
    fields: &[Field],
    current: usize,
    body: usize,
    theme: &Theme,
    rows: &mut Vec<Line<'static>>,
) -> (Option<(usize, usize)>, Vec<&'static str>) {
    let field = &fields[current];
    let mut heading = field.label.clone();
    if fields.len() > 1 {
        heading = format!("{}/{} · {heading}", current + 1, fields.len());
    }
    if field.required {
        heading.push_str(" (required)");
    }
    rows.extend(wrapped_text(
        &heading,
        Style::default().add_modifier(Modifier::BOLD),
        body,
    ));
    if field.prompt != field.label {
        rows.extend(wrapped_text(&field.prompt, theme.dim, body));
    }
    let mut cursor = None;
    match &field.kind {
        Kind::Text(input) => {
            let placeholder = if field.required {
                "Type your answer"
            } else {
                "Type your answer (optional)"
            };
            let (lines, (row, column)) = input.render(placeholder, body, theme);
            cursor = Some((rows.len() + row, column));
            rows.extend(lines);
        }
        Kind::Select {
            options,
            cursor: at,
            chosen,
        } => {
            for (index, (label, _)) in options.iter().enumerate() {
                let detail = (*chosen == Some(index)).then_some("✓");
                rows.extend(choice(index, label, detail, index == *at, body, theme));
            }
        }
    }
    (cursor, form_tips(field, current, fields.len()))
}

/// Supported fields: strings, booleans, and single-choice enums.
fn fields(schema: &Value) -> Option<Vec<Field>> {
    if schema["type"] != "object" {
        return None;
    }
    let required: HashSet<&str> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let fields = schema["properties"]
        .as_object()?
        .iter()
        .map(|(id, property)| field(id, property, required.contains(id.as_str())))
        .collect::<Option<Vec<_>>>()?;
    (!fields.is_empty()).then_some(fields)
}

fn select_kind(property: &Value, options: Vec<(String, Value)>) -> Kind {
    let chosen = options
        .iter()
        .position(|(_, value)| Some(value) == property.get("default"));
    Kind::Select {
        cursor: chosen.unwrap_or(0),
        chosen,
        options,
    }
}

fn enum_options(property: &Value) -> Option<Vec<(String, Value)>> {
    let names = property["enumNames"].as_array();
    property["enum"]
        .as_array()?
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let name = names
                .and_then(|names| names.get(index))
                .unwrap_or(value)
                .as_str()?;
            Some((name.to_owned(), Value::String(value.as_str()?.to_owned())))
        })
        .collect()
}

fn one_of_options(property: &Value) -> Option<Vec<(String, Value)>> {
    property["oneOf"]
        .as_array()?
        .iter()
        .map(|entry| {
            let value = entry["const"].as_str()?;
            let title = entry["title"].as_str().unwrap_or(value);
            Some((title.to_owned(), Value::String(value.to_owned())))
        })
        .collect()
}

fn string_kind(property: &Value) -> Option<Kind> {
    if property["enum"].is_array() {
        return Some(select_kind(property, enum_options(property)?));
    }
    if property["oneOf"].is_array() {
        return Some(select_kind(property, one_of_options(property)?));
    }
    Some(Kind::Text(Input::default()))
}

fn field(id: &str, property: &Value, required: bool) -> Option<Field> {
    let label = property["title"].as_str().unwrap_or(id).to_owned();
    let prompt = property["description"]
        .as_str()
        .map_or_else(|| label.clone(), str::to_owned);
    let kind = match property["type"].as_str()? {
        "boolean" => select_kind(
            property,
            vec![
                ("True".into(), Value::Bool(true)),
                ("False".into(), Value::Bool(false)),
            ],
        ),
        "string" => string_kind(property)?,
        _ => return None,
    };
    Some(Field {
        id: id.to_owned(),
        label,
        prompt,
        required,
        kind,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::ColorLevel;
    use serde_json::json;

    fn rendered(form: &mut Elicitation) -> String {
        let theme = Theme::fixture(ColorLevel::TrueColor, false);
        form.render(80, 24, &theme)
            .0
            .into_iter()
            .map(|line| {
                line.spans
                    .into_iter()
                    .map(|span| span.content.into_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn tab_and_shift_tab_navigate_multifield_forms() {
        let request = json!({
            "mode": "form",
            "message": "Deploy config",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "env": {"type": "string", "title": "Environment", "enum": ["dev", "prod"]},
                    "owner": {"type": "string", "title": "Owner"},
                    "note": {"type": "string", "title": "Note"}
                },
                "required": ["env", "owner"]
            }
        });
        let mut form = Elicitation::new("deploy", &request);
        assert!(rendered(&mut form).contains("1/3 · Environment"));

        form.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(rendered(&mut form).contains("2/3 · Note"));

        form.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(rendered(&mut form).contains("3/3 · Owner"));

        form.key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert!(rendered(&mut form).contains("2/3 · Note"));

        form.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT));
        assert!(rendered(&mut form).contains("1/3 · Environment"));
    }
}
