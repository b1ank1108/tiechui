use std::io::{BufRead, Write};
use std::sync::Arc;

use clap::ArgMatches;
use tiechui_module_mcp::{
    DeclineElicitation, McpModule,
    oauth::{CallbackError, CallbackHandle, Login, MAX_CALLBACK_URL_BYTES, OAuthStore},
};
use tiechui_plugin_api::CancellationToken;
use tiechui_tools::exec::StdinEchoGuard;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ManualPasteMode {
    HiddenTty,
    NonTty,
    Unavailable,
}

fn prepare_manual_paste<G>(
    echo_result: std::io::Result<Option<G>>,
    spawn_reader: impl FnOnce() -> std::io::Result<()>,
    err_out: &mut impl Write,
) -> (Option<G>, ManualPasteMode) {
    let (mut echo_guard, mode_on_spawn) = match echo_result {
        Ok(Some(guard)) => (Some(guard), ManualPasteMode::HiddenTty),
        Ok(None) => (None, ManualPasteMode::NonTty),
        Err(err) => {
            let _ = writeln!(
                err_out,
                "Warning: could not disable terminal echo on TTY ({err}); disabling manual callback paste to avoid echoing credentials; waiting for local loopback callback only."
            );
            let _ = err_out.flush();
            return (None, ManualPasteMode::Unavailable);
        }
    };
    match spawn_reader() {
        Ok(()) => (echo_guard, mode_on_spawn),
        Err(err) => {
            drop(echo_guard.take());
            let _ = writeln!(
                err_out,
                "Warning: could not start manual callback reader ({err}); waiting for local loopback callback."
            );
            let _ = err_out.flush();
            (None, ManualPasteMode::Unavailable)
        }
    }
}

fn write_login_prompt(
    out: &mut impl Write,
    name: &str,
    authorization_url: &str,
    manual_mode: bool,
    paste_mode: ManualPasteMode,
) -> Result<(), String> {
    match paste_mode {
        ManualPasteMode::Unavailable => {
            if manual_mode {
                writeln!(
                    out,
                    "No local browser mode (--no-browser / remote session). Open this URL in a browser on your local machine to authorize {name}:\n{authorization_url}\nWarning: manual stdin callback paste is unavailable; waiting for the local loopback callback only."
                )
                .map_err(|e| e.to_string())?;
            } else {
                writeln!(
                    out,
                    "Authorize {name} by opening this URL in your browser:\n{authorization_url}\nWarning: manual stdin callback paste is unavailable; waiting for the local loopback callback only."
                )
                .map_err(|e| e.to_string())?;
            }
        }
        ManualPasteMode::HiddenTty => {
            if manual_mode {
                writeln!(
                    out,
                    "No local browser mode (--no-browser / remote session). Open this URL in a browser on your local machine to authorize {name}:\n{authorization_url}\nAfter authorizing, paste the full redirect URL here and press Enter (input hidden on TTY; or wait for the local callback):"
                )
                .map_err(|e| e.to_string())?;
            } else {
                writeln!(
                    out,
                    "Authorize {name} by opening this URL in your browser:\n{authorization_url}\nWaiting for callback (you can also paste the full redirect URL here and press Enter; input hidden on TTY):"
                )
                .map_err(|e| e.to_string())?;
            }
        }
        ManualPasteMode::NonTty => {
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
        }
    }
    out.flush().map_err(|e| e.to_string())
}

#[derive(Debug, PartialEq, Eq)]
enum BoundedLine {
    Eof,
    Line(String),
    TooLong,
    InvalidUtf8,
}

fn read_bounded_line(reader: &mut impl BufRead, max_bytes: usize) -> std::io::Result<BoundedLine> {
    let mut buf = Vec::new();
    let mut too_long = false;
    let mut saw_any = false;
    loop {
        let available = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            if !saw_any {
                return Ok(BoundedLine::Eof);
            }
            break;
        }
        saw_any = true;
        let (consume_len, found_newline) = match available.iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None => (available.len(), false),
        };
        if !too_long {
            let slice = &available[..consume_len];
            if buf.len() + slice.len() > max_bytes {
                too_long = true;
                buf.clear();
            } else {
                buf.extend_from_slice(slice);
            }
        }
        reader.consume(consume_len);
        if found_newline {
            break;
        }
    }
    if too_long {
        return Ok(BoundedLine::TooLong);
    }
    match String::from_utf8(buf) {
        Ok(line) => Ok(BoundedLine::Line(line)),
        Err(_) => Ok(BoundedLine::InvalidUtf8),
    }
}

fn read_callback_lines(
    mut reader: impl BufRead,
    handle: &CallbackHandle,
    err_out: &mut impl Write,
) {
    let max_line_bytes = MAX_CALLBACK_URL_BYTES + 2;
    loop {
        if handle.is_consumed() {
            break;
        }
        let line = match read_bounded_line(&mut reader, max_line_bytes) {
            Ok(BoundedLine::Eof) | Err(_) => break,
            Ok(BoundedLine::TooLong) => {
                if handle.is_consumed() {
                    break;
                }
                let _ = writeln!(
                    err_out,
                    "Invalid callback URL: input exceeds maximum length. Paste the full redirect URL and press Enter:"
                );
                let _ = err_out.flush();
                continue;
            }
            Ok(BoundedLine::InvalidUtf8) => {
                if handle.is_consumed() {
                    break;
                }
                let _ = writeln!(
                    err_out,
                    "Invalid callback URL: input must be valid UTF-8. Paste the full redirect URL and press Enter:"
                );
                let _ = err_out.flush();
                continue;
            }
            Ok(BoundedLine::Line(line)) => line,
        };
        if handle.is_consumed() {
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

fn spawn_stdin_callback_reader(handle: CallbackHandle) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("mcp-oauth-stdin".into())
        .spawn(move || {
            let stdin = std::io::stdin();
            let mut stderr = std::io::stderr();
            read_callback_lines(stdin.lock(), &handle, &mut stderr);
        })
        .map(|_| ())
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
    let (echo_guard, paste_mode) = {
        let mut stderr = std::io::stderr().lock();
        prepare_manual_paste(
            StdinEchoGuard::suppress(),
            || spawn_stdin_callback_reader(login.callback_handle()),
            &mut stderr,
        )
    };
    {
        let mut stdout = std::io::stdout().lock();
        write_login_prompt(
            &mut stdout,
            name,
            &login.authorization_url,
            manual_mode,
            paste_mode,
        )?;
    }
    let finished = login.finish(cancel).await;
    drop(echo_guard);
    finished.map_err(|e| e.to_string())?;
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

    #[test]
    #[allow(clippy::unwrap_used)]
    fn read_bounded_line_caps_length_recovers_from_invalid_utf8_and_handles_eof() {
        let mut input = Vec::new();
        input.extend_from_slice(&[b'a'; 64]);
        input.push(b'\n');
        input.extend_from_slice(&[0xff, 0xfe, b'\n']);
        input.extend_from_slice(b"http://127.0.0.1:8080/callback/ok?code=1&state=2\r\n");

        let mut cursor = std::io::Cursor::new(input);
        assert_eq!(
            read_bounded_line(&mut cursor, 56).unwrap(),
            BoundedLine::TooLong
        );
        assert_eq!(
            read_bounded_line(&mut cursor, 56).unwrap(),
            BoundedLine::InvalidUtf8
        );
        assert_eq!(
            read_bounded_line(&mut cursor, 56).unwrap(),
            BoundedLine::Line("http://127.0.0.1:8080/callback/ok?code=1&state=2\r\n".into())
        );
        assert_eq!(
            read_bounded_line(&mut cursor, 56).unwrap(),
            BoundedLine::Eof
        );

        let mut unterminated_long = std::io::Cursor::new(vec![b'x'; 200]);
        assert_eq!(
            read_bounded_line(&mut unterminated_long, 32).unwrap(),
            BoundedLine::TooLong
        );
        assert_eq!(
            read_bounded_line(&mut unterminated_long, 32).unwrap(),
            BoundedLine::Eof
        );
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn login_prompt_and_manual_paste_handle_tty_echo_failure_and_non_tty_honestly() {
        let mut stderr = Vec::new();
        let mut spawned = false;
        let (guard, mode) = prepare_manual_paste::<()>(
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "tcsetattr failed",
            )),
            || {
                spawned = true;
                Ok(())
            },
            &mut stderr,
        );
        assert!(guard.is_none());
        assert_eq!(mode, ManualPasteMode::Unavailable);
        assert!(
            !spawned,
            "must not start manual reader when TTY echo failed"
        );
        let warn = String::from_utf8(stderr).unwrap();
        assert!(warn.contains("could not disable terminal echo on TTY"));
        assert!(warn.contains("tcsetattr failed"));

        let mut out = Vec::new();
        write_login_prompt(&mut out, "demo", "https://example.test/auth", true, mode).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("https://example.test/auth"));
        assert!(text.contains("manual stdin callback paste is unavailable"));
        assert!(!text.contains("input hidden on TTY"));
        assert!(!text.contains("paste the full redirect URL here"));

        let mut stderr = Vec::new();
        let (guard, mode) = prepare_manual_paste::<()>(Ok(None), || Ok(()), &mut stderr);
        assert!(guard.is_none());
        assert_eq!(mode, ManualPasteMode::NonTty);
        assert!(stderr.is_empty());
        let mut out = Vec::new();
        write_login_prompt(&mut out, "demo", "https://example.test/auth", true, mode).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("paste the full redirect URL here"));
        assert!(!text.contains("input hidden on TTY"));

        let mut stderr = Vec::new();
        let (guard, mode) = prepare_manual_paste(Ok(Some(())), || Ok(()), &mut stderr);
        assert!(guard.is_some());
        assert_eq!(mode, ManualPasteMode::HiddenTty);
        let mut out = Vec::new();
        write_login_prompt(&mut out, "demo", "https://example.test/auth", true, mode).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("input hidden on TTY"));
    }
}
