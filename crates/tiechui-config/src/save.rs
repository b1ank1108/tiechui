use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

use toml_edit::{
    Array, ArrayOfTables, Document, DocumentMut, InlineTable, Item, Key, Table, TableLike, Value,
};

use crate::load::{check_layer, parse_providers, read_optional};
use crate::{
    ConfigError, McpServerConfig, ModelConfig, StatusLineConfig, StatusLineItem, ThinkingLevelValue,
};

/// Edit one dotted TOML key, retaining surrounding comments and unrelated formatting.
/// Quoted key segments are supported. Configuration validation happens when loading.
pub fn save_preference(path: &Path, key: &str, value: Value) -> Result<(), ConfigError> {
    save_preference_checked(path, key, value, |_, _| Ok(()))
}

/// Like [`save_preference`], but runs `check` on the candidate TOML text in memory before
/// persisting atomically via CAS replacement. On validation error the file on disk is untouched.
pub fn save_preference_checked(
    path: &Path,
    key: &str,
    value: Value,
    check: impl FnOnce(&Path, &str) -> Result<(), ConfigError>,
) -> Result<(), ConfigError> {
    let Some((value, force_private)) = prepare_preference_value(path, key, value)? else {
        return remove_preference_checked(path, key, check);
    };
    let original = read_optional(path)?;
    let text = original.as_deref().unwrap_or("");
    let rendered = render_preference_edit(path, key, text, value)?;
    check(path, &rendered)?;
    replace_with_mode(path, key, original, &rendered, force_private)
}

fn prepare_preference_value(
    path: &Path,
    key: &str,
    value: Value,
) -> Result<Option<(Value, bool)>, ConfigError> {
    if key == "worktrees.post_create_script" {
        return Err(ConfigError::new(
            path,
            key,
            "post_create_script is only allowed in project configuration",
        ));
    }
    if key == "terminal.shell"
        && let Some(raw) = value.as_str()
    {
        return Ok(crate::normalize_terminal_shell(Some(raw))
            .map(|normalized| (Value::from(normalized), false)));
    }
    if key == "network.proxy"
        && let Some(raw) = value.as_str()
    {
        let normalized = crate::normalize_proxy_url(raw)
            .map_err(|message| ConfigError::new(path, "network", message))?;
        return Ok(normalized.map(|url| {
            let force_private = crate::proxy_has_credentials(&url);
            (Value::from(url), force_private)
        }));
    }
    Ok(Some((value, false)))
}

fn render_preference_edit(
    path: &Path,
    key: &str,
    text: &str,
    mut value: Value,
) -> Result<String, ConfigError> {
    let document =
        Document::parse(text).map_err(|error| ConfigError::new(path, key, error.message()))?;
    let keys = Key::parse(key).map_err(|error| ConfigError::new(path, key, error.message()))?;
    let span = keys
        .iter()
        .try_fold(document.as_item(), |item, key| item.get(key.get()))
        .and_then(Item::as_value)
        .and_then(Value::span);
    value.decor_mut().clear();
    if let Some(span) = span {
        // Rendering a whole document normalizes newlines, including unrelated CRLF lines.
        let mut rendered = text.to_owned();
        rendered.replace_range(span, &value.to_string());
        Ok(rendered)
    } else {
        let mut document = document.into_mut();
        set_value(document.as_item_mut(), &keys, value)
            .map_err(|message| ConfigError::new(path, key, message))?;
        Ok(preserve_unchanged_text(text, &document.to_string()))
    }
}

/// Removes one dotted TOML key, retaining surrounding comments and unrelated formatting.
pub fn remove_preference(path: &Path, key: &str) -> Result<(), ConfigError> {
    remove_preference_checked(path, key, |_, _| Ok(()))
}

/// Like [`remove_preference`], but runs `check` on the candidate TOML text in memory before
/// persisting atomically via CAS replacement. On validation error the file on disk is untouched.
pub fn remove_preference_checked(
    path: &Path,
    key: &str,
    check: impl FnOnce(&Path, &str) -> Result<(), ConfigError>,
) -> Result<(), ConfigError> {
    let original = read_optional(path)?;
    let text = original.as_deref().unwrap_or("");
    let mut document: DocumentMut = text
        .parse()
        .map_err(|error: toml_edit::TomlError| ConfigError::new(path, key, error.message()))?;
    let keys = Key::parse(key).map_err(|error| ConfigError::new(path, key, error.message()))?;
    let (last, parents) = keys
        .split_last()
        .ok_or_else(|| ConfigError::new(path, key, "expected a non-empty key"))?;
    let removed = parents
        .iter()
        .try_fold(document.as_item_mut(), |item, key| item.get_mut(key.get()))
        .and_then(Item::as_table_like_mut)
        .and_then(|table| table.remove(last.get()));
    if removed.is_none() {
        check(path, text)?;
        return Ok(());
    }
    let rendered = preserve_unchanged_text(text, &document.to_string());
    check(path, &rendered)?;
    replace(path, key, original, &rendered)
}

/// Appends a `[name]` provider table, rendered as TOML, unless `name` is already declared.
pub fn add_provider(path: &Path, name: &str, table: &str) -> Result<(), ConfigError> {
    let original = read_optional(path)?;
    let text = original.as_deref().unwrap_or("");
    let document =
        Document::parse(text).map_err(|error| ConfigError::new(path, name, error.message()))?;
    if document.contains_key(name) {
        return Err(ConfigError::new(path, name, "provider already exists"));
    }
    let separator = match text {
        "" => "",
        text if text.ends_with('\n') => "\n",
        _ => "\n\n",
    };
    let rendered = format!("{text}{separator}{table}");
    replace(path, name, original, &rendered)
}

/// Sets a provider's wire, address and, when given, inline key in place of `api_key_env`,
/// declaring the provider if it is new. A file holding a key is readable by its owner alone.
pub fn save_provider(
    path: &Path,
    name: &str,
    wire: &str,
    base_url: Option<&str>,
    api_key: Option<&str>,
) -> Result<(), ConfigError> {
    if name.is_empty() || name.contains('/') {
        return Err(ConfigError::new(
            path,
            name,
            "provider names are not empty and have no /",
        ));
    }
    edit_providers(path, name, |document| {
        upsert_provider_table(document, name, wire, base_url, api_key)
    })?;
    if api_key.is_some() {
        set_private_permissions(path, name)?;
    }
    Ok(())
}

fn upsert_provider_table(
    document: &mut DocumentMut,
    name: &str,
    wire: &str,
    base_url: Option<&str>,
    api_key: Option<&str>,
) -> Result<(), &'static str> {
    let fresh = !document.contains_key(name);
    let provider = document
        .entry(name)
        .or_insert(Item::Table(Table::new()))
        .as_table_mut()
        .ok_or("the provider is not a table")?;
    if fresh {
        provider.decor_mut().set_prefix("\n");
    }
    put(provider, "wire", wire.into());
    match base_url {
        Some(url) => put(provider, "base_url", url.into()),
        None => drop(provider.remove("base_url")),
    }
    if let Some(key) = api_key {
        put(provider, "api_key", key.into());
        provider.remove("api_key_env");
    }
    Ok(())
}

pub fn remove_provider(path: &Path, name: &str) -> Result<(), ConfigError> {
    edit_providers(path, name, |document| {
        document
            .remove(name)
            .map(drop)
            .ok_or("the provider is not declared")
    })
}

/// Writes a model's limits, reasoning, thinking levels and image input, keeping its other keys.
/// `previous` names the model to update; without it the model is added.
pub fn save_model(
    path: &Path,
    provider: &str,
    previous: Option<&str>,
    model: &ModelConfig,
) -> Result<(), ConfigError> {
    edit_providers(path, provider, |document| {
        let models = models(document, provider)?;
        let table = target_model_table(models, previous, &model.id)?;
        write_model_fields(table, model)
    })
}

fn target_model_table<'a>(
    models: &'a mut ArrayOfTables,
    previous: Option<&str>,
    id: &str,
) -> Result<&'a mut Table, &'static str> {
    if previous != Some(id) && position(models, id).is_some() {
        return Err("the model is already declared");
    }
    match previous {
        Some(prev) => {
            let index = position(models, prev).ok_or("the model is not declared")?;
            models.get_mut(index).ok_or("the model is not declared")
        }
        None => {
            let mut table = Table::new();
            table.decor_mut().set_prefix("\n");
            models.push(table);
            let last = models.len() - 1;
            models.get_mut(last).ok_or("the model is not declared")
        }
    }
}

fn write_model_fields(table: &mut Table, model: &ModelConfig) -> Result<(), &'static str> {
    let count = |n: u64| {
        i64::try_from(n)
            .map(Value::from)
            .map_err(|_| "a limit is too large")
    };
    put(table, "id", model.id.as_str().into());
    put(table, "context_window", count(model.context_window)?);
    put(table, "max_output", count(model.max_output)?);
    put(table, "reasoning", model.reasoning.into());
    match model
        .thinking_levels
        .as_ref()
        .filter(|levels| !levels.is_empty())
    {
        Some(levels) => put(
            table,
            "thinking_levels",
            Value::InlineTable(encode_thinking_levels(levels)?),
        ),
        None => drop(table.remove("thinking_levels")),
    }
    put(table, "images", model.images.into());
    Ok(())
}

fn encode_thinking_levels(
    levels: &BTreeMap<crate::ThinkingLevel, ThinkingLevelValue>,
) -> Result<InlineTable, &'static str> {
    let mut inline = InlineTable::new();
    for (level, value) in levels {
        let name = serde_json::to_value(level)
            .ok()
            .and_then(|name| name.as_str().map(str::to_owned))
            .ok_or("a thinking level has no name")?;
        let value = match value {
            ThinkingLevelValue::Wire(wire) => Value::from(wire.as_str()),
            ThinkingLevelValue::Unsupported(_) => Value::from(false),
        };
        inline.insert(&name, value);
    }
    Ok(inline)
}

pub fn remove_model(path: &Path, provider: &str, id: &str) -> Result<(), ConfigError> {
    edit_providers(path, provider, |document| {
        let models = models(document, provider)?;
        models.remove(position(models, id).ok_or("the model is not declared")?);
        Ok(())
    })
}

/// Writes an MCP server's command or address, arguments, environment, headers, call timeout and
/// switch, keeping its other keys. `previous` names the server to update, which takes `name`;
/// without it the server is added.
pub fn save_mcp_server(
    path: &Path,
    previous: Option<&str>,
    name: &str,
    server: &McpServerConfig,
) -> Result<(), ConfigError> {
    if name.is_empty() {
        return Err(ConfigError::new(path, name, "server names are not empty"));
    }
    let edit = |document: &mut DocumentMut| {
        let inline = document
            .get("mcp_servers")
            .is_some_and(Item::is_inline_table);
        let servers = document
            .entry("mcp_servers")
            .or_insert_with(|| {
                let mut table = Table::new();
                table.set_implicit(true);
                Item::Table(table)
            })
            .as_table_like_mut()
            .ok_or("mcp_servers is not a table")?;
        let mut item = match previous {
            Some(previous) => servers
                .remove(previous)
                .ok_or("the server is not declared")?,
            None if inline => Item::Value(Value::InlineTable(InlineTable::new())),
            None => {
                let mut table = Table::new();
                table.decor_mut().set_prefix("\n");
                Item::Table(table)
            }
        };
        if servers.contains_key(name) {
            return Err("the server is already declared");
        }
        let table = item
            .as_table_like_mut()
            .ok_or("the server is not a table")?;
        write_mcp_server_fields(table, server);
        servers.insert(name, item);
        Ok(())
    };
    edit_file(path, name, edit, check_layer)
}

fn write_mcp_server_fields(table: &mut dyn TableLike, server: &McpServerConfig) {
    let text = |text: &Option<String>| text.as_deref().map(Value::from);
    let pairs = |pairs: &BTreeMap<String, String>| {
        (!pairs.is_empty()).then(|| {
            Value::InlineTable(
                pairs
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect(),
            )
        })
    };
    let args = (!server.args.is_empty())
        .then(|| Value::Array(server.args.iter().map(String::as_str).collect::<Array>()));
    for (key, value) in [
        ("command", text(&server.command)),
        ("args", args),
        ("env", pairs(&server.env)),
        ("url", text(&server.url)),
        ("http_headers", pairs(&server.http_headers)),
        ("tool_timeout_sec", server.tool_timeout_sec.map(Value::from)),
        (
            "enabled",
            (server.enabled == Some(false)).then(|| false.into()),
        ),
    ] {
        match value {
            Some(value) => put(table, key, value),
            None => drop(table.remove(key)),
        }
    }
}

pub fn remove_mcp_server(path: &Path, name: &str) -> Result<(), ConfigError> {
    let edit = |document: &mut DocumentMut| {
        document
            .get_mut("mcp_servers")
            .and_then(Item::as_table_like_mut)
            .and_then(|servers| servers.remove(name))
            .map(drop)
            .ok_or("the server is not declared")
    };
    edit_file(path, name, edit, check_layer)
}

/// Edits `providers.toml` in place and saves it only if every provider still loads.
fn edit_providers(
    path: &Path,
    name: &str,
    edit: impl FnOnce(&mut DocumentMut) -> Result<(), &'static str>,
) -> Result<(), ConfigError> {
    edit_file(path, name, edit, parse_providers)
}

/// Edits a file in place and saves it only if `check` accepts the result.
fn edit_file<T>(
    path: &Path,
    name: &str,
    edit: impl FnOnce(&mut DocumentMut) -> Result<(), &'static str>,
    check: impl FnOnce(&Path, &str) -> Result<T, ConfigError>,
) -> Result<(), ConfigError> {
    let original = read_optional(path)?;
    let text = original.as_deref().unwrap_or("");
    let mut document = Document::parse(text)
        .map_err(|error| ConfigError::new(path, name, error.message()))?
        .into_mut();
    edit(&mut document).map_err(|message| ConfigError::new(path, name, message))?;
    let rendered = preserve_unchanged_text(text, &document.to_string());
    check(path, &rendered)?;
    replace(path, name, original, &rendered)
}

/// A provider's models as `[[name.models]]` tables, converting an inline array.
fn models<'a>(
    document: &'a mut DocumentMut,
    provider: &str,
) -> Result<&'a mut ArrayOfTables, &'static str> {
    let provider = document
        .get_mut(provider)
        .and_then(Item::as_table_mut)
        .ok_or("the provider is not declared")?;
    if let Some(inline) = provider.remove("models") {
        let tables = inline
            .into_array_of_tables()
            .map_err(|_| "models are not tables")?;
        provider.insert("models", Item::ArrayOfTables(tables));
    }
    provider
        .entry("models")
        .or_insert(Item::ArrayOfTables(ArrayOfTables::new()))
        .as_array_of_tables_mut()
        .ok_or("models are not tables")
}

fn position(models: &ArrayOfTables, id: &str) -> Option<usize> {
    models
        .iter()
        .position(|model| model.get("id").and_then(Item::as_str) == Some(id))
}

/// Replaces a value, keeping its comments, or adds it.
fn put(table: &mut dyn TableLike, key: &str, mut value: Value) {
    match table.get_mut(key).and_then(Item::as_value_mut) {
        Some(previous) => {
            *value.decor_mut() = previous.decor().clone();
            *previous = value;
        }
        None => drop(table.insert(key, Item::Value(value))),
    }
}

/// Replaces `path` atomically unless it changed since `original` was read. New files are 0600.
fn replace(
    path: &Path,
    key: &str,
    original: Option<String>,
    rendered: &str,
) -> Result<(), ConfigError> {
    replace_with_mode(path, key, original, rendered, false)
}

fn replace_with_mode(
    path: &Path,
    key: &str,
    original: Option<String>,
    rendered: &str,
    force_private: bool,
) -> Result<(), ConfigError> {
    if original.as_deref() == Some(rendered) {
        return if force_private {
            set_private_permissions(path, key)
        } else {
            Ok(())
        };
    }
    let target = match &original {
        Some(_) => fs::canonicalize(path)
            .map_err(|error| ConfigError::new(path, key, error.to_string()))?,
        None => path.to_owned(),
    };
    let parent = target
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    create_parent_dir(parent, path, key)?;
    let permissions = original
        .is_some()
        .then(|| target_permissions(&target, path, key, force_private))
        .transpose()?;
    let temporary = stage_temp_file(parent, path, key, rendered, permissions)?;
    persist_if_unchanged(temporary, path, &target, key, &original)
}

fn set_private_permissions(path: &Path, key: &str) -> Result<(), ConfigError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|error| ConfigError::new(path, key, error.to_string()))?;
    }
    #[cfg(not(unix))]
    let _ = (path, key);
    Ok(())
}

fn create_parent_dir(parent: &Path, err_path: &Path, key: &str) -> Result<(), ConfigError> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(parent)
        .map_err(|error| ConfigError::new(err_path, key, error.to_string()))
}

fn target_permissions(
    target: &Path,
    err_path: &Path,
    key: &str,
    force_private: bool,
) -> Result<fs::Permissions, ConfigError> {
    #[cfg(unix)]
    if force_private {
        use std::os::unix::fs::PermissionsExt;
        return Ok(fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = force_private;
    fs::metadata(target)
        .map(|meta| meta.permissions())
        .map_err(|error| ConfigError::new(err_path, key, error.to_string()))
}

fn stage_temp_file(
    parent: &Path,
    err_path: &Path,
    key: &str,
    rendered: &str,
    permissions: Option<fs::Permissions>,
) -> Result<tempfile::NamedTempFile, ConfigError> {
    let io_err = |error: std::io::Error| ConfigError::new(err_path, key, error.to_string());
    let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(io_err)?;
    temporary.write_all(rendered.as_bytes()).map_err(io_err)?;
    if let Some(permissions) = permissions {
        temporary
            .as_file()
            .set_permissions(permissions)
            .map_err(io_err)?;
    }
    temporary.as_file().sync_all().map_err(io_err)?;
    Ok(temporary)
}

fn persist_if_unchanged(
    temporary: tempfile::NamedTempFile,
    path: &Path,
    target: &Path,
    key: &str,
    original: &Option<String>,
) -> Result<(), ConfigError> {
    let target_moved = original.is_some() && fs::canonicalize(path).ok().as_deref() != Some(target);
    if read_optional(path)?.as_ref() != original.as_ref() || target_moved {
        return Err(ConfigError::new(
            path,
            key,
            "configuration changed while saving; retry the edit",
        ));
    }
    temporary
        .persist(target)
        .map(|_| ())
        .map_err(|error| ConfigError::new(path, key, error.error.to_string()))
}

fn preserve_unchanged_text(original: &str, rendered: &str) -> String {
    let before = original.replace("\r\n", "\n");
    let after = rendered.replace("\r\n", "\n");
    let prefix: usize = before
        .chars()
        .zip(after.chars())
        .take_while(|(left, right)| left == right)
        .map(|(ch, _)| ch.len_utf8())
        .sum();
    let suffix: usize = before[prefix..]
        .chars()
        .rev()
        .zip(after[prefix..].chars().rev())
        .take_while(|(left, right)| left == right)
        .map(|(ch, _)| ch.len_utf8())
        .sum();
    let start = original_offset(original, prefix);
    let end = original_offset(original, before.len() - suffix);
    let inserted = &after[prefix..after.len() - suffix];
    let inserted = if original.contains("\r\n") {
        inserted.replace('\n', "\r\n")
    } else {
        inserted.to_owned()
    };
    format!("{}{}{}", &original[..start], inserted, &original[end..])
}

// Map an offset in newline-normalized text back to the original bytes.
fn original_offset(original: &str, mut offset: usize) -> usize {
    for (index, ch) in original.char_indices() {
        if offset == 0 {
            return index;
        }
        if ch == '\r' && original.as_bytes().get(index + 1) == Some(&b'\n') {
            continue;
        }
        offset -= ch.len_utf8();
    }
    original.len()
}

/// Writes the `[tui.status_line]` keys, each edit keeping the file's formatting.
pub fn save_status_line(path: &Path, line: &StatusLineConfig) -> Result<(), ConfigError> {
    let items =
        |items: &[StatusLineItem]| Value::Array(items.iter().map(|item| item.id()).collect());
    save_preference(path, "tui.status_line.items", items(&line.items))?;
    save_preference(
        path,
        "tui.status_line.use_theme_colors",
        Value::from(line.use_theme_colors),
    )?;
    save_preference(path, "tui.status_line.icons", items(&line.icons))
}

fn set_value(item: &mut Item, keys: &[Key], mut value: Value) -> Result<(), &'static str> {
    let Some((key, remaining)) = keys.split_first() else {
        return Err("expected a non-empty key");
    };
    let inline = item.is_inline_table();
    let table = item
        .as_table_like_mut()
        .ok_or("key crosses a value that is not a table")?;
    let entry = table.entry_format(key).or_insert(Item::None);
    if remaining.is_empty() {
        if let Some(previous) = entry.as_value() {
            value.decor_mut().clone_from(previous.decor());
        } else if !entry.is_none() {
            return Err("key names a table, not a preference value");
        }
        *entry = Item::Value(value);
    } else {
        if entry.is_none() {
            *entry = if inline {
                Item::Value(Value::InlineTable(InlineTable::new()))
            } else {
                let mut table = Table::new();
                table.set_implicit(true);
                Item::Table(table)
            };
        }
        set_value(entry, remaining, value)?;
    }
    Ok(())
}
