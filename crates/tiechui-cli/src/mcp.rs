use std::io::{BufRead, Write};
use std::sync::Arc;

use clap::ArgMatches;
use tiechui_module_mcp::{
    DeclineElicitation, McpModule,
    oauth::{CallbackError, CallbackHandle, Login, OAuthStore},
};
use tiechui_plugin_api::CancellationToken;

fn has_nonempty_env(lookup: &impl Fn(&str) -> Option<String>, key: &str) -> bool {
    lookup(key).is_some_and(|value| !value.trim().is_empty())
}

fn is_remote_or_headless_env(
    require_display: bool,
    lookup: impl Fn(&str) -> Option<String>,
) -> bool {
    let ssh = ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .into_iter()
        .any(|key| has_nonempty_env(&lookup, key));
    if ssh {
        return true;
    }
    require_display
        && !has_nonempty_env(&lookup, "DISPLAY")
        && !has_nonempty_env(&lookup, "WAYLAND_DISPLAY")
}

fn prefers_manual_callback(no_browser: bool) -> bool {
    no_browser
        || is_remote_or_headless_env(cfg!(all(unix, not(target_os = "macos"))), |key| {
            std::env::var(key).ok()
        })
}

fn write_login_prompt(
    out: &mut impl Write,
    name: &str,
    authorization_url: &str,
    manual_mode: bool,
) -> Result<(), String> {
    if manual_mode {
        writeln!(
            out,
            "No local browser mode (--no-browser / remote session). Open this URL in a browser on your local machine to authorize {name}:\n{authorization_url}\nAfter authorizing, paste the full redirect URL here and press Enter (or wait for the local callback):"
        )
        .map_err(|e| e.to_string())?;
    } else {
        writeln!(
            out,
            "Authorize {name} by opening this URL in your browser:\n{authorization_url}\nWaiting for callback (you can also paste the full redirect URL here and press Enter):"
        )
        .map_err(|e| e.to_string())?;
    }
    out.flush().map_err(|e| e.to_string())
}

fn read_callback_lines(
    mut reader: impl BufRead,
    handle: &CallbackHandle,
    err_out: &mut impl Write,
) {
    let mut line = String::new();
    loop {
        line.clear();
        let Ok(count) = reader.read_line(&mut line) else {
            break;
        };
        if count == 0 || handle.is_consumed() {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match handle.submit_callback_url(trimmed) {
            Ok(()) | Err(CallbackError::Consumed) => break,
            Err(CallbackError::Invalid(reason)) => {
                let _ = writeln!(
                    err_out,
                    "Invalid callback URL: {reason}. Paste the full redirect URL and press Enter:"
                );
                let _ = err_out.flush();
            }
        }
    }
}

fn spawn_stdin_callback_reader(handle: CallbackHandle) {
    let _ = std::thread::Builder::new()
        .name("mcp-oauth-stdin".into())
        .spawn(move || {
            let stdin = std::io::stdin();
            let mut stderr = std::io::stderr();
            read_callback_lines(stdin.lock(), &handle, &mut stderr);
        });
}

async fn run_login(
    name: &str,
    store: OAuthStore,
    args: &ArgMatches,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let scopes = args
        .get_many::<String>("scopes")
        .map(|s| s.cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    let manual_mode = prefers_manual_callback(args.get_flag("no-browser"));
    let login = Login::begin(store, &scopes, cancel)
        .await
        .map_err(|e| e.to_string())?;
    {
        let mut stdout = std::io::stdout().lock();
        write_login_prompt(&mut stdout, name, &login.authorization_url, manual_mode)?;
    }
    spawn_stdin_callback_reader(login.callback_handle());
    login.finish(cancel).await.map_err(|e| e.to_string())?;
    writeln!(std::io::stdout().lock(), "Logged in to MCP server {name}.").map_err(|e| e.to_string())
}

pub(crate) async fn run(command: &str, args: &ArgMatches) -> Result<(), String> {
    let (cwd, paths, home) = crate::trust::command_locations(args)?;
    let cancel = CancellationToken::new();
    let trusted = crate::trust::is_trusted(&home, &cwd, &cancel)?;
    let loaded =
        tiechui_config::load(&paths, trusted, &toml::Table::new()).map_err(|e| e.to_string())?;
    if command != "list" {
        let name = args
            .get_one::<String>("server")
            .ok_or("missing server name")?;
        let server = loaded
            .config
            .mcp_servers
            .get(name)
            .cloned()
            .ok_or_else(|| format!("No MCP server named {name}"))?;
        let url = server
            .url
            .as_deref()
            .filter(|_| server.command.is_none())
            .ok_or("OAuth requires a Streamable HTTP server")?;
        let store = OAuthStore::new(&home, name, url, loaded.config.network.clone());
        let operation = async {
            match command {
                "login" => run_login(name, store, args, &cancel).await?,
                "logout" => {
                    store.logout(&cancel).await.map_err(|e| e.to_string())?;
                    writeln!(std::io::stdout(), "Logged out of MCP server {name}.")
                        .map_err(|e| e.to_string())?;
                }
                _ => return Err("unknown MCP command".into()),
            }
            Ok(())
        };
        return tokio::select! {
            result = operation => result,
            _ = tokio::signal::ctrl_c() => { cancel.cancel(); Err("Operation aborted".into()) },
        };
    }
    let module = McpModule::from_config_live(
        &loaded.config,
        &cwd,
        paths.project.as_deref(),
        trusted,
        cancel.clone(),
        Arc::new(DeclineElicitation),
        Some(&home),
    );
    tokio::select! {
        _ = module.wait_for_startup(cancel.clone()) => {},
        _ = tokio::signal::ctrl_c() => cancel.cancel(),
    }
    let statuses = module.statuses();
    let diagnostics: Vec<_> = loaded.diagnostics.iter().map(|diagnostic| {
        tiechui_plugin_api::serde_json::json!({"path":diagnostic.file,"key":diagnostic.key,"reason":format!("{:?}",diagnostic.reason)})
    }).collect();
    let mut stdout = std::io::stdout().lock();
    if args.get_flag("json") {
        serde_json::to_writer_pretty(
            &mut stdout,
            &serde_json::json!({"servers":statuses,"config_diagnostics":diagnostics}),
        )
        .map_err(|e| e.to_string())?;
        writeln!(stdout).map_err(|e| e.to_string())?;
    } else {
        for server in statuses {
            writeln!(stdout, "{}\t{:?}", server.name, server.state).map_err(|e| e.to_string())?;
            if let Some(oauth) = server.oauth {
                writeln!(stdout, "  OAuth: {oauth}").map_err(|e| e.to_string())?;
            }
            for tool in server.tools {
                writeln!(stdout, "  {tool}").map_err(|e| e.to_string())?;
            }
            if let Some(error) = server.error {
                writeln!(stdout, "  error: {error}").map_err(|e| e.to_string())?;
            }
            for diagnostic in server.diagnostics {
                writeln!(stdout, "  diagnostic: {diagnostic}").map_err(|e| e.to_string())?;
            }
        }
        for diagnostic in diagnostics {
            writeln!(stdout, "config: {diagnostic}").map_err(|e| e.to_string())?;
        }
    }
    cancel.cancel();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup_from<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            vars.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    #[test]
    fn detects_ssh_and_headless_linux_environments() {
        assert!(is_remote_or_headless_env(
            false,
            lookup_from(&[("SSH_CONNECTION", "10.0.0.1 1234 10.0.0.2 22")])
        ));
        assert!(is_remote_or_headless_env(
            false,
            lookup_from(&[("SSH_CLIENT", "10.0.0.1 1234 22")])
        ));
        assert!(is_remote_or_headless_env(
            false,
            lookup_from(&[("SSH_TTY", "/dev/pts/0")])
        ));
        assert!(!is_remote_or_headless_env(
            false,
            lookup_from(&[("SSH_TTY", "   ")])
        ));
        assert!(is_remote_or_headless_env(true, lookup_from(&[])));
        assert!(!is_remote_or_headless_env(
            true,
            lookup_from(&[("DISPLAY", ":0")])
        ));
        assert!(!is_remote_or_headless_env(
            true,
            lookup_from(&[("WAYLAND_DISPLAY", "wayland-0")])
        ));
        assert!(!is_remote_or_headless_env(false, lookup_from(&[])));
    }
}
