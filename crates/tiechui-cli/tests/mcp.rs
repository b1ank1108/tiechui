#![allow(clippy::unwrap_used)]

#[path = "../../../tests/support/env.rs"]
mod env_support;

use std::path::Path;
use std::process::{Command, Output};

#[tokio::test]
async fn oauth_login_and_logout_use_the_selected_profile() {
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/mcp-cli-tests");
    std::fs::create_dir_all(&root).unwrap();
    let temp = tempfile::tempdir_in(root).unwrap();
    let server = MockServer::start().await;
    let base = server.uri();
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-protected-resource/mcp"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"resource":format!("{base}/mcp"), "authorization_servers":[base]}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET")).and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issuer":base,"authorization_endpoint":format!("{base}/authorize"),"token_endpoint":format!("{base}/token"),"registration_endpoint":format!("{base}/register"),"code_challenge_methods_supported":["S256"]}))).mount(&server).await;
    Mock::given(method("POST"))
        .and(path("/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"client_id":"cli-fixture"})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"access_token":"cli-fake-token","token_type":"Bearer","expires_in":3600}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    std::fs::write(
        temp.path().join("config.toml"),
        format!("[mcp_servers.fixture]\nurl = '{base}/mcp'\nenabled = false\n"),
    )
    .unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_chui"))
        .env_clear()
        .envs(env_support::windows_env())
        .env("HOME", temp.path())
        .env("TIECHUI_HOME", temp.path())
        .current_dir(temp.path())
        .args(["mcp", "login", "fixture"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let url = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(line) = output.next_line().await.unwrap() {
            if line.starts_with("http://") {
                return line;
            }
        }
        panic!("login did not print authorization URL");
    })
    .await
    .unwrap();
    let url = reqwest::Url::parse(&url).unwrap();
    let fields: std::collections::BTreeMap<_, _> = url.query_pairs().into_owned().collect();
    let mut callback = reqwest::Url::parse(&fields["redirect_uri"]).unwrap();
    callback.query_pairs_mut().extend_pairs([
        ("code", "fixture-code"),
        ("state", fields["state"].as_str()),
    ]);
    assert!(reqwest::get(callback).await.unwrap().status().is_success());
    assert!(child.wait().await.unwrap().success());
    let status = run(temp.path(), temp.path(), &["mcp", "list", "--json"]);
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["servers"][0]["oauth"], "authenticated");
    assert!(
        run(temp.path(), temp.path(), &["mcp", "logout", "fixture"])
            .status
            .success()
    );
    let status = run(temp.path(), temp.path(), &["mcp", "list", "--json"]);
    assert!(String::from_utf8_lossy(&status.stdout).contains("logged_out"));
    assert!(
        !run(temp.path(), temp.path(), &["mcp", "login", "unknown"])
            .status
            .success()
    );
}

fn fixture_provider(home: &Path, base_url: &str) {
    std::fs::write(home.join("providers.toml"), format!("[fixture]\nwire = 'anthropic-messages'\nbase_url = '{base_url}'\napi_key_env = 'TC_MCP_FAKE_KEY'\nmodels = [{{id = 'model', context_window = 200000, max_output = 4096}}]\n")).unwrap();
}

fn run(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_chui"))
        .env_clear()
        .envs(env_support::windows_env())
        .env("HOME", home)
        .env("TIECHUI_HOME", home)
        .args(args)
        .arg("--cwd")
        .arg(cwd)
        .output()
        .unwrap()
}

#[test]
fn list_reports_failures_disabled_servers_unknown_keys_and_project_trust() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/mcp-cli-tests");
    std::fs::create_dir_all(&root).unwrap();
    let temp = tempfile::tempdir_in(root).unwrap();
    let home = temp.path().join("home");
    let cwd = temp.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(cwd.join(".agents")).unwrap();
    std::fs::write(home.join("config.toml"), "[mcp_servers.disabled]\ncommand = '/nonexistent/disabled'\nenabled = false\nfuture_option = true\n[mcp_servers.failed]\ncommand = '/nonexistent/failed'\n").unwrap();
    std::fs::write(
        cwd.join(".agents/config.toml"),
        "[mcp_servers.project]\ncommand = '/nonexistent/project'\n",
    )
    .unwrap();
    let list = || {
        let output = run(&home, &cwd, &["mcp", "list", "--json"]);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let untrusted = list();
    assert_eq!(untrusted["servers"].as_array().unwrap().len(), 2);
    assert_eq!(untrusted["servers"][0]["state"], "disabled");
    assert_eq!(untrusted["servers"][1]["state"], "failed");
    assert!(
        !untrusted["servers"][1]["error"]
            .as_str()
            .unwrap()
            .is_empty()
    );
    assert!(
        untrusted["config_diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["key"] == "mcp_servers.disabled.future_option")
    );
    assert!(run(&home, &cwd, &["trust", "allow"]).status.success());
    assert_eq!(list()["servers"].as_array().unwrap().len(), 3);
    let text = run(&home, &cwd, &["mcp", "list"]);
    assert!(text.status.success());
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("disabled\tDisabled"));
    assert!(text.contains("failed\tFailed"));
    assert!(text.contains("error:"));
}

#[tokio::test]
async fn exec_first_turn_finishes_while_server_is_still_starting() {
    use std::time::Duration;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/mcp-cli-tests");
    std::fs::create_dir_all(&root).unwrap();
    let temp = tempfile::tempdir_in(root).unwrap();
    let home = temp.path().join("home");
    let cwd = temp.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();
    let provider = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            include_str!("../../tiechui-providers/tests/fixtures/e2e/anthropic-resume.sse"),
            "text/event-stream",
        ))
        .mount(&provider)
        .await;
    fixture_provider(&home, &provider.uri());
    std::fs::write(home.join("config.toml"), "model = 'fixture/model'\n[mcp_servers.slow]\ncommand = '/bin/sleep'\nargs = ['30']\nstartup_timeout_sec = 30\n").unwrap();
    let output = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_chui"))
            .env_clear()
            .envs(env_support::windows_env())
            .env("HOME", &home)
            .env("TIECHUI_HOME", &home)
            .env("TC_MCP_FAKE_KEY", "fixture-only")
            .args(["exec", "Hello", "--cwd"])
            .arg(&cwd)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(output.status.success(), "{output:?}");
    let requests = provider.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert!(!body["tools"].to_string().contains("mcp__slow"));
}

#[tokio::test]
async fn exec_first_request_includes_a_server_that_starts_promptly() {
    use std::time::Duration;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/mcp-cli-tests");
    std::fs::create_dir_all(&root).unwrap();
    let temp = tempfile::tempdir_in(root).unwrap();
    let provider = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            include_str!("../../tiechui-providers/tests/fixtures/e2e/anthropic-resume.sse"),
            "text/event-stream",
        ))
        .mount(&provider)
        .await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(405))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(|request: &wiremock::Request| {
            let request: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let (result, delay) = match request["method"].as_str().unwrap_or_default() {
                "initialize" => (serde_json::json!({"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}), 500),
                "tools/list" => (serde_json::json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}), 0),
                _ => return ResponseTemplate::new(202),
            };
            ResponseTemplate::new(200)
                .insert_header("mcp-session-id", "fixture")
                .set_body_json(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                .set_delay(Duration::from_millis(delay))
        })
        .mount(&server)
        .await;
    fixture_provider(temp.path(), &provider.uri());
    std::fs::write(
        temp.path().join("config.toml"),
        format!(
            "model = 'fixture/model'\n[mcp_servers.http]\nurl = '{}'\n",
            server.uri()
        ),
    )
    .unwrap();
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_chui"))
        .env_clear()
        .envs(env_support::windows_env())
        .env("HOME", temp.path())
        .env("TIECHUI_HOME", temp.path())
        .env("TC_MCP_FAKE_KEY", "fixture-only")
        .args(["exec", "Hello", "--cwd"])
        .arg(temp.path())
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let requests = provider.received_requests().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert!(
        body["tools"].to_string().contains("mcp__http__echo"),
        "{body}"
    );
}

#[tokio::test]
async fn list_http_tools_sends_static_headers_and_environment_bearer_token() {
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method},
    };
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/mcp-cli-tests");
    std::fs::create_dir_all(&root).unwrap();
    let temp = tempfile::tempdir_in(root).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(405))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    Mock::given(method("POST")).and(header("authorization", "Bearer fixture-only")).and(header("x-fixture", "static-value"))
        .respond_with(|request: &wiremock::Request| {
            let request: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let result = match request["method"].as_str().unwrap_or_default() {
                "initialize" => serde_json::json!({"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}),
                "tools/list" => serde_json::json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}),
                _ => return ResponseTemplate::new(202),
            };
            ResponseTemplate::new(200).insert_header("mcp-session-id", "fixture").set_body_json(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
        }).mount(&server).await;
    std::fs::write(temp.path().join("config.toml"), format!("[mcp_servers.http]\nurl = '{}'\nbearer_token_env_var = 'TC_MCP_FIXTURE_TOKEN'\nhttp_headers = {{ x-fixture = 'static-value' }}\n", server.uri())).unwrap();
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_chui"))
        .env_clear()
        .envs(env_support::windows_env())
        .env("HOME", temp.path())
        .env("TIECHUI_HOME", temp.path())
        .env("TC_MCP_FIXTURE_TOKEN", "fixture-only")
        .args(["mcp", "list", "--json", "--cwd"])
        .arg(temp.path())
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let list: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(list["servers"][0]["state"], "ready", "{list}");
    assert_eq!(list["servers"][0]["tools"][0], "mcp__http__echo");
}

async fn mount_oauth_mock_with_token_expect(expected_tokens: u64) -> wiremock::MockServer {
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };
    let server = MockServer::start().await;
    let base = server.uri();
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-protected-resource/mcp"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"resource":format!("{base}/mcp"), "authorization_servers":[base]}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"),
            "registration_endpoint": format!("{base}/register"),
            "code_challenge_methods_supported": ["S256"]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"client_id":"cli-fixture"})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"access_token":"cli-fake-token","token_type":"Bearer","expires_in":3600}),
        ))
        .expect(expected_tokens)
        .mount(&server)
        .await;
    server
}

async fn mount_oauth_mock() -> wiremock::MockServer {
    mount_oauth_mock_with_token_expect(1).await
}

fn prepare_oauth_profile(base: &str) -> tempfile::TempDir {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/mcp-cli-tests");
    std::fs::create_dir_all(&root).unwrap();
    let temp = tempfile::tempdir_in(root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::write(
        temp.path().join("config.toml"),
        format!("[mcp_servers.fixture]\nurl = '{base}/mcp'\nenabled = false\n"),
    )
    .unwrap();
    temp
}

#[tokio::test]
async fn oauth_login_no_browser_manual_paste_retries_mismatch_writes_0600_and_passes_doctor() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let server = mount_oauth_mock().await;
    let temp = prepare_oauth_profile(&server.uri());
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_chui"))
        .env_clear()
        .envs(env_support::windows_env())
        .env("HOME", temp.path())
        .env("TIECHUI_HOME", temp.path())
        .current_dir(temp.path())
        .args(["mcp", "login", "fixture", "--no-browser"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();

    let mut banner = Vec::new();
    let auth_url = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(line) = stdout.next_line().await.unwrap() {
            if line.starts_with("http://") {
                return line;
            }
            banner.push(line);
        }
        panic!("login did not print authorization URL");
    })
    .await
    .unwrap();
    assert!(
        banner
            .iter()
            .any(|line| line.to_ascii_lowercase().contains("no-browser")
                || line.to_ascii_lowercase().contains("remote")),
        "expected remote/no-browser guidance in banner: {banner:?}"
    );

    let url = reqwest::Url::parse(&auth_url).unwrap();
    let fields: std::collections::BTreeMap<_, _> = url.query_pairs().into_owned().collect();
    let mut wrong_path = reqwest::Url::parse(&fields["redirect_uri"]).unwrap();
    wrong_path.set_path("/callback/wrong");
    wrong_path.query_pairs_mut().extend_pairs([
        ("code", "fixture-code"),
        ("state", fields["state"].as_str()),
    ]);

    let mut wrong_state = reqwest::Url::parse(&fields["redirect_uri"]).unwrap();
    wrong_state
        .query_pairs_mut()
        .extend_pairs([("code", "fixture-code"), ("state", "wrong-state")]);

    let mut missing_code = reqwest::Url::parse(&fields["redirect_uri"]).unwrap();
    missing_code
        .query_pairs_mut()
        .extend_pairs([("state", fields["state"].as_str())]);

    for (invalid_input, expected_hint) in [
        ("not-a-url".to_owned(), "invalid"),
        (wrong_path.to_string(), "path"),
        (wrong_state.to_string(), "state"),
        (missing_code.to_string(), "code"),
    ] {
        stdin
            .write_all(format!("{invalid_input}\n").as_bytes())
            .await
            .unwrap();
        stdin.flush().await.unwrap();
        let err_line = tokio::time::timeout(std::time::Duration::from_secs(10), stderr.next_line())
            .await
            .unwrap()
            .unwrap()
            .expect("expected mismatch prompt on stderr");
        assert!(
            err_line.to_ascii_lowercase().contains(expected_hint),
            "expected '{expected_hint}' in stderr prompt, got: {err_line}"
        );
    }

    // Oversized line (> 16 KiB) and invalid UTF-8 line must both recover cleanly.
    let mut oversized = vec![b'x'; 20 * 1024];
    oversized.push(b'\n');
    stdin.write_all(&oversized).await.unwrap();
    stdin.flush().await.unwrap();
    let err_line = tokio::time::timeout(std::time::Duration::from_secs(10), stderr.next_line())
        .await
        .unwrap()
        .unwrap()
        .expect("expected length prompt on stderr");
    assert!(
        err_line.to_ascii_lowercase().contains("length"),
        "expected length hint, got: {err_line}"
    );

    stdin.write_all(&[0xff, 0xfe, b'\n']).await.unwrap();
    stdin.flush().await.unwrap();
    let err_line = tokio::time::timeout(std::time::Duration::from_secs(10), stderr.next_line())
        .await
        .unwrap()
        .unwrap()
        .expect("expected utf-8 prompt on stderr");
    assert!(
        err_line.to_ascii_lowercase().contains("utf-8"),
        "expected utf-8 hint, got: {err_line}"
    );

    let mut valid_callback = reqwest::Url::parse(&fields["redirect_uri"]).unwrap();
    valid_callback.query_pairs_mut().extend_pairs([
        ("code", "fixture-code"),
        ("state", fields["state"].as_str()),
    ]);
    stdin
        .write_all(format!("{valid_callback}\n").as_bytes())
        .await
        .unwrap();
    stdin.flush().await.unwrap();

    let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success(), "chui mcp login failed: {status:?}");
    drop(stdin);

    let token_requests: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|req| req.url.path() == "/token")
        .collect();
    assert_eq!(token_requests.len(), 1);
    let token_body = String::from_utf8(token_requests[0].body.clone()).unwrap();
    let token_fields: std::collections::BTreeMap<_, _> =
        reqwest::Url::parse(&format!("http://localhost/?{token_body}"))
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
    assert_eq!(token_fields["grant_type"], "authorization_code");
    assert_eq!(token_fields["code"], "fixture-code");
    assert_eq!(token_fields["redirect_uri"], fields["redirect_uri"]);
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};
    assert_eq!(
        URL_SAFE_NO_PAD.encode(Sha256::digest(token_fields["code_verifier"].as_bytes())),
        fields["code_challenge"]
    );

    let token_path = std::fs::read_dir(temp.path().join("mcp-oauth"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|p| p.extension().is_some_and(|ext| ext == "json"))
        .expect("credential file should exist");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&token_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    tiechui_config::private::open_read(&token_path).unwrap();

    let list = run(temp.path(), temp.path(), &["mcp", "list", "--json"]);
    let list_json: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(list_json["servers"][0]["oauth"], "authenticated");

    let doctor = Command::new(env!("CARGO_BIN_EXE_chui"))
        .env_clear()
        .envs(env_support::windows_env())
        .env("HOME", temp.path())
        .env("TIECHUI_HOME", temp.path())
        .args(["doctor", "--profile"])
        .arg(temp.path())
        .output()
        .unwrap();
    let doctor_out = String::from_utf8_lossy(&doctor.stdout);
    let doctor_err = String::from_utf8_lossy(&doctor.stderr);
    assert!(
        doctor.status.success() && doctor_out.contains("Doctor: OK"),
        "doctor failed: status={:?}\nstdout:\n{doctor_out}\nstderr:\n{doctor_err}",
        doctor.status
    );
}

#[tokio::test]
async fn oauth_login_loopback_succeeds_with_eof_stdin_and_open_stdin_without_hanging() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    for (stdin_mode, ssh_env) in [("null", false), ("open", true)] {
        let server = mount_oauth_mock().await;
        let temp = prepare_oauth_profile(&server.uri());
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_chui"));
        cmd.env_clear()
            .envs(env_support::windows_env())
            .env("HOME", temp.path())
            .env("TIECHUI_HOME", temp.path())
            .current_dir(temp.path())
            .args(["mcp", "login", "fixture"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if ssh_env {
            cmd.env("SSH_CONNECTION", "127.0.0.1 12345 127.0.0.1 22");
        }
        if stdin_mode == "null" {
            cmd.stdin(std::process::Stdio::null());
        } else {
            cmd.stdin(std::process::Stdio::piped());
        }
        let mut child = cmd.spawn().unwrap();
        let _keep_stdin_open = child.stdin.take();
        let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();

        let mut banner = Vec::new();
        let auth_url = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(line) = stdout.next_line().await.unwrap() {
                if line.starts_with("http://") {
                    return line;
                }
                banner.push(line);
            }
            panic!("login did not print authorization URL");
        })
        .await
        .unwrap();
        if ssh_env {
            assert!(
                banner
                    .iter()
                    .any(|line| line.to_ascii_lowercase().contains("remote")
                        || line.to_ascii_lowercase().contains("no-browser")),
                "expected remote guidance under SSH_CONNECTION: {banner:?}"
            );
        }

        let url = reqwest::Url::parse(&auth_url).unwrap();
        let fields: std::collections::BTreeMap<_, _> = url.query_pairs().into_owned().collect();
        let mut callback = reqwest::Url::parse(&fields["redirect_uri"]).unwrap();
        callback.query_pairs_mut().extend_pairs([
            ("code", "fixture-code"),
            ("state", fields["state"].as_str()),
        ]);
        assert!(reqwest::get(callback).await.unwrap().status().is_success());

        let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(
            status.success(),
            "loopback login with stdin={stdin_mode} failed: {status:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn oauth_login_suppresses_tty_echo_on_paste_and_restores_on_exit_and_cancel() {
    use std::ffi::CStr;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::process::Stdio;

    let open_pty = || -> (OwnedFd, OwnedFd) {
        let master_fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
        assert!(master_fd >= 0, "posix_openpt failed");
        let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
        assert_eq!(unsafe { libc::grantpt(master.as_raw_fd()) }, 0);
        assert_eq!(unsafe { libc::unlockpt(master.as_raw_fd()) }, 0);
        let name_ptr = unsafe { libc::ptsname(master.as_raw_fd()) };
        assert!(!name_ptr.is_null());
        let slave_path = unsafe { CStr::from_ptr(name_ptr) }.to_owned();
        let slave_fd = unsafe { libc::open(slave_path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
        assert!(slave_fd >= 0, "open slave pty failed");
        let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };
        let flags = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_GETFL) };
        assert_eq!(
            unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        (master, slave)
    };

    let echo_enabled = |fd: libc::c_int| -> bool {
        let mut term = std::mem::MaybeUninit::<libc::termios>::zeroed();
        assert_eq!(unsafe { libc::tcgetattr(fd, term.as_mut_ptr()) }, 0);
        let term = unsafe { term.assume_init() };
        (term.c_lflag & libc::ECHO) != 0
    };

    let read_until = |master: &OwnedFd, needle: &str| -> String {
        let mut collected = String::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut file = std::fs::File::from(master.try_clone().unwrap());
        let mut buf = [0u8; 4096];
        while std::time::Instant::now() < deadline {
            match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    collected.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if collected.contains(needle) {
                        return collected;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(err) => panic!("pty read error: {err}"),
            }
        }
        panic!("timed out waiting for '{needle}' in PTY output: {collected:?}");
    };

    // 1. Successful manual paste hides the pasted authorization code and restores ECHO.
    let server = mount_oauth_mock().await;
    let temp = prepare_oauth_profile(&server.uri());
    let (master, slave) = open_pty();
    assert!(echo_enabled(slave.as_raw_fd()));

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_chui"))
        .env_clear()
        .envs(env_support::windows_env())
        .env("HOME", temp.path())
        .env("TIECHUI_HOME", temp.path())
        .current_dir(temp.path())
        .args(["mcp", "login", "fixture", "--no-browser"])
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave.try_clone().unwrap()))
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let prompt_out = read_until(&master, "press Enter");
    assert!(
        !echo_enabled(slave.as_raw_fd()),
        "ECHO must be disabled while waiting"
    );
    let auth_line = prompt_out
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("http://"))
        .expect("authorization URL line in PTY output");
    let url = reqwest::Url::parse(auth_line).unwrap();
    let fields: std::collections::BTreeMap<_, _> = url.query_pairs().into_owned().collect();
    let mut valid_callback = reqwest::Url::parse(&fields["redirect_uri"]).unwrap();
    valid_callback.query_pairs_mut().extend_pairs([
        ("code", "SECRET_CLI_PTY_CODE"),
        ("state", fields["state"].as_str()),
    ]);

    let mut master_writer = std::fs::File::from(master.try_clone().unwrap());
    master_writer
        .write_all(format!("{valid_callback}\n").as_bytes())
        .unwrap();
    master_writer.flush().unwrap();

    let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success(), "PTY login failed: {status:?}");
    let tail_out = read_until(&master, "Logged in to MCP server fixture.");
    assert!(
        !tail_out.contains("SECRET_CLI_PTY_CODE"),
        "authorization code leaked to PTY output: {tail_out:?}"
    );
    assert!(
        echo_enabled(slave.as_raw_fd()),
        "ECHO must be restored after successful login"
    );

    // 2. Cancellation via SIGINT also restores ECHO.
    let server2 = mount_oauth_mock_with_token_expect(0).await;
    let temp2 = prepare_oauth_profile(&server2.uri());
    let (master2, slave2) = open_pty();
    assert!(echo_enabled(slave2.as_raw_fd()));

    let mut child2 = tokio::process::Command::new(env!("CARGO_BIN_EXE_chui"))
        .env_clear()
        .envs(env_support::windows_env())
        .env("HOME", temp2.path())
        .env("TIECHUI_HOME", temp2.path())
        .current_dir(temp2.path())
        .args(["mcp", "login", "fixture", "--no-browser"])
        .stdin(Stdio::from(slave2.try_clone().unwrap()))
        .stdout(Stdio::from(slave2.try_clone().unwrap()))
        .stderr(Stdio::from(slave2.try_clone().unwrap()))
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let _ = read_until(&master2, "press Enter");
    assert!(!echo_enabled(slave2.as_raw_fd()));
    let pid = child2.id().unwrap() as i32;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
    let status2 = tokio::time::timeout(std::time::Duration::from_secs(10), child2.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(!status2.success());
    assert!(
        echo_enabled(slave2.as_raw_fd()),
        "ECHO must be restored after SIGINT cancellation"
    );
}
