#![allow(clippy::unwrap_used)]
mod support;

use axum::{
    Json, Router,
    extract::State,
    http::{Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Url;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tiechui_module_mcp::{
    DeclineElicitation, McpModule, ServerState,
    oauth::{CallbackError, Login, MAX_CALLBACK_URL_BYTES, OAuthStore},
};
use tiechui_plugin_api::{
    CancellationToken, McpOrigin, McpServerConfig, McpServerDefinition, Module, ModuleConfig,
    Registry,
    serde_json::{self, Value, json},
};

#[derive(Clone)]
struct Server {
    base: String,
    redirect: Arc<Mutex<String>>,
    challenge: Arc<Mutex<String>>,
    refreshes: Arc<AtomicUsize>,
    exchanges: Arc<AtomicUsize>,
    wrong_issuer: Arc<AtomicUsize>,
    refresh_delay: Arc<AtomicUsize>,
}

async fn metadata(State(s): State<Server>) -> Json<Value> {
    Json(
        json!({"issuer":if s.wrong_issuer.load(Ordering::SeqCst) == 0 { s.base.clone() } else { format!("{}/changed",s.base) },
        "authorization_endpoint":format!("{}/authorize",s.base),"token_endpoint":format!("{}/token",s.base),
        "registration_endpoint":format!("{}/register",s.base),"code_challenge_methods_supported":["S256"],
        "scopes_supported":["tools"],"authorization_response_iss_parameter_supported":true}),
    )
}
async fn register(State(s): State<Server>, Json(body): Json<Value>) -> Json<Value> {
    assert_eq!(body["token_endpoint_auth_method"], "none");
    assert_eq!(body["application_type"], "native");
    *s.redirect.lock().unwrap() = body["redirect_uris"][0].as_str().unwrap().into();
    Json(json!({"client_id":"fixture-client","token_endpoint_auth_method":"none"}))
}
async fn token(State(s): State<Server>, body: String) -> Json<Value> {
    let fields: BTreeMap<String, String> = Url::parse(&format!("http://localhost/?{body}"))
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect();
    assert_eq!(fields["resource"], format!("{}/mcp", s.base));
    assert_eq!(fields["client_id"], "fixture-client");
    if fields["grant_type"] == "authorization_code" {
        assert_eq!(fields["code"], "fixture-code");
        assert_eq!(fields["redirect_uri"], *s.redirect.lock().unwrap());
        assert_eq!(
            URL_SAFE_NO_PAD.encode(Sha256::digest(fields["code_verifier"].as_bytes())),
            *s.challenge.lock().unwrap()
        );
        s.exchanges.fetch_add(1, Ordering::SeqCst);
        Json(
            json!({"access_token":"initial-token","token_type":"Bearer","refresh_token":"first-refresh","expires_in":3600}),
        )
    } else {
        assert_eq!(fields["grant_type"], "refresh_token");
        assert_eq!(fields["refresh_token"], "first-refresh");
        s.refreshes.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(
            s.refresh_delay.load(Ordering::SeqCst) as u64,
        ))
        .await;
        Json(
            json!({"access_token":"refreshed-token","token_type":"Bearer","refresh_token":"rotated-refresh","expires_in":3600}),
        )
    }
}
async fn authorize_mcp(
    State(s): State<Server>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    if request
        .headers()
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        == Some("Bearer refreshed-token")
    {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(
                "www-authenticate",
                format!("Bearer resource_metadata=\"{}/resource\"", s.base),
            )],
        )
            .into_response()
    }
}

struct Fixture {
    temp: tempfile::TempDir,
    server: Server,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Fixture {
    async fn new() -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/oauth-tests");
        fs::create_dir_all(&root).unwrap();
        let temp = tempfile::tempdir_in(root).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = Server {
            base: format!("http://{}", listener.local_addr().unwrap()),
            redirect: Arc::default(),
            challenge: Arc::default(),
            refreshes: Arc::default(),
            exchanges: Arc::default(),
            wrong_issuer: Arc::default(),
            refresh_delay: Arc::default(),
        };
        let resource =
            json!({"resource":format!("{}/mcp",server.base),"authorization_servers":[server.base]});
        let mcp = rmcp::transport::streamable_http_server::StreamableHttpService::new(
            || Ok(support::TestServer::default()), Arc::new(rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default()), Default::default());
        let protected =
            Router::new()
                .nest_service("/mcp", mcp)
                .layer(middleware::from_fn_with_state(
                    server.clone(),
                    authorize_mcp,
                ));
        let app = Router::new()
            .merge(protected)
            .route("/resource", get(move || async { Json(resource) }))
            .route("/.well-known/oauth-authorization-server", get(metadata))
            .route("/register", post(register))
            .route("/token", post(token))
            .with_state(server.clone());
        let task = tokio::spawn(async {
            axum::serve(listener, app).await.unwrap();
        });
        Self { temp, server, task }
    }
    fn url(&self) -> String {
        format!("{}/mcp", self.server.base)
    }
    fn store(&self) -> OAuthStore {
        OAuthStore::new(self.temp.path(), "fixture", &self.url(), Default::default())
    }
    async fn begin(&self) -> (Login, Url) {
        let login = Login::begin(self.store(), &[], &CancellationToken::new())
            .await
            .unwrap();
        let authorization = Url::parse(&login.authorization_url).unwrap();
        let fields: BTreeMap<_, _> = authorization.query_pairs().into_owned().collect();
        assert_eq!(fields["code_challenge_method"], "S256");
        assert_eq!(fields["resource"], self.url());
        assert_eq!(fields["scope"], "tools");
        *self.server.challenge.lock().unwrap() = fields["code_challenge"].clone();
        let mut callback = Url::parse(&fields["redirect_uri"]).unwrap();
        callback.query_pairs_mut().extend_pairs([
            ("code", "fixture-code"),
            ("state", fields["state"].as_str()),
            ("iss", self.server.base.as_str()),
        ]);
        (login, callback)
    }
    async fn login(&self) {
        let (login, callback) = self.begin().await;
        let cancel = CancellationToken::new();
        let (result, response) = tokio::join!(login.finish(&cancel), reqwest::get(callback));
        result.unwrap();
        assert!(response.unwrap().status().is_success());
    }
    fn token_path(&self) -> std::path::PathBuf {
        fs::read_dir(self.temp.path().join("mcp-oauth"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|s| s == "json"))
            .unwrap()
    }
    fn expire(&self, refresh: bool) {
        let path = self.token_path();
        let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["received_at"] = json!(0);
        if !refresh {
            value["tokens"]["refresh_token"] = Value::Null;
        }
        fs::write(path, value.to_string()).unwrap();
    }
}

#[tokio::test]
async fn login_refresh_rotation_permissions_status_transport_and_logout() {
    let f = Fixture::new().await;
    let cancel = CancellationToken::new();
    assert_eq!(f.store().status(), "logged_out");
    f.login().await;
    assert_eq!(f.store().status(), "authenticated");
    assert_eq!(
        f.store().access_token(&cancel).await.unwrap().as_deref(),
        Some("initial-token")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(f.token_path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    tiechui_plugin_api::private::open_read(&f.token_path()).unwrap();
    f.expire(true);
    assert_eq!(f.store().status(), "expired");
    let store = f.store();
    let (one, two) = tokio::join!(store.access_token(&cancel), store.access_token(&cancel));
    assert_eq!(one.unwrap(), two.unwrap());
    assert_eq!(f.server.refreshes.load(Ordering::SeqCst), 1);
    let tokens: Value = serde_json::from_slice(&fs::read(f.token_path()).unwrap()).unwrap();
    assert_eq!(tokens["tokens"]["refresh_token"], "rotated-refresh");
    let module = McpModule::start_with_profile(
        vec![McpServerDefinition {
            name: "fixture".into(),
            origin: McpOrigin::Extension("fixture".into()),
            config: McpServerConfig {
                url: Some(f.url()),
                ..Default::default()
            },
        }],
        f.temp.path(),
        true,
        cancel.clone(),
        Arc::new(DeclineElicitation),
        Some(f.temp.path()),
        Default::default(),
    );
    module.wait_for_startup(cancel.clone()).await;
    assert_eq!(
        module.statuses()[0].state,
        ServerState::Ready,
        "{:?}",
        module.statuses()
    );
    assert_eq!(module.statuses()[0].oauth.as_deref(), Some("authenticated"));
    let mut registry = Registry::default();
    module
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    let status = registry.commands()[0]
        .run("", cancel.clone())
        .await
        .unwrap();
    assert!(status.contains("OAuth: authenticated"));
    assert!(!status.contains("refreshed-token"));
    store.logout(&cancel).await.unwrap();
    assert_eq!(module.statuses()[0].oauth.as_deref(), Some("logged_out"));
    assert!(store.access_token(&cancel).await.unwrap().is_none());
    store.logout(&cancel).await.unwrap();
    cancel.cancel();
}

#[tokio::test]
async fn expiry_without_refresh_and_changed_issuer_require_login() {
    let f = Fixture::new().await;
    let cancel = CancellationToken::new();
    f.login().await;
    f.expire(false);
    assert!(
        f.store()
            .access_token(&cancel)
            .await
            .unwrap_err()
            .0
            .contains("expired")
    );
    f.login().await;
    f.expire(true);
    f.server.wrong_issuer.store(1, Ordering::SeqCst);
    assert!(f.store().access_token(&cancel).await.is_err());
    assert_eq!(f.server.refreshes.load(Ordering::SeqCst), 0);
    assert_eq!(
        OAuthStore::new(
            f.temp.path(),
            "fixture",
            "http://127.0.0.1:1/mcp",
            Default::default()
        )
        .status(),
        "logged_out"
    );
}

#[tokio::test]
async fn cancelled_refresh_persists_rotation_before_logout() {
    let f = Fixture::new().await;
    f.login().await;
    f.expire(true);
    f.server.refresh_delay.store(200, Ordering::SeqCst);
    let cancel = CancellationToken::new();
    let worker_cancel = cancel.clone();
    let store = f.store();
    let worker = tokio::spawn(async move { store.access_token(&worker_cancel).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while f.server.refreshes.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), worker)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    f.store().logout(&CancellationToken::new()).await.unwrap();
    assert_eq!(f.store().status(), "logged_out");
    assert_eq!(f.server.refreshes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn invalid_state_and_path_do_not_exchange_code_and_cancellation_closes_listener() {
    let f = Fixture::new().await;
    let (login, callback) = f.begin().await;
    let cancel = CancellationToken::new();
    let waiter_cancel = cancel.clone();
    let waiter = tokio::spawn(async move { login.finish(&waiter_cancel).await });
    let mut wrong = callback.clone();
    wrong.set_query(Some("code=fixture-code&state=wrong"));
    assert_eq!(
        reqwest::get(wrong).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    let mut wrong = callback.clone();
    wrong.set_path("/callback/wrong");
    assert_eq!(
        reqwest::get(wrong).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(f.server.exchanges.load(Ordering::SeqCst), 0);
    cancel.cancel();
    assert!(waiter.await.unwrap().is_err());
    assert!(reqwest::get(callback).await.is_err());
    assert_eq!(f.store().status(), "logged_out");
}

#[tokio::test]
async fn issuer_bound_callback_rejects_missing_or_wrong_issuer() {
    for issuer in [None, Some("http://127.0.0.1:1")] {
        let f = Fixture::new().await;
        let (login, mut callback) = f.begin().await;
        let fields: Vec<_> = callback
            .query_pairs()
            .filter(|(key, _)| key != "iss")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        callback.set_query(None);
        callback.query_pairs_mut().extend_pairs(fields);
        if let Some(issuer) = issuer {
            callback.query_pairs_mut().append_pair("iss", issuer);
        }
        let cancel = CancellationToken::new();
        let (result, _) = tokio::join!(login.finish(&cancel), reqwest::get(callback));
        assert!(result.unwrap_err().0.contains("issuer mismatch"));
        assert_eq!(f.server.exchanges.load(Ordering::SeqCst), 0);
    }
}

fn with_query_pairs(base: &Url, pairs: &[(&str, &str)]) -> Url {
    let mut url = base.clone();
    url.set_query(None);
    url.query_pairs_mut().extend_pairs(pairs.iter().copied());
    url
}

#[tokio::test]
async fn manual_callback_rejects_invalid_inputs_recoverably_then_succeeds_with_0600_credentials() {
    let f = Fixture::new().await;
    let (login, callback) = f.begin().await;
    let state = callback
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let handle = login.callback_handle();
    let cancel = CancellationToken::new();
    let waiter_cancel = cancel.clone();
    let waiter = tokio::spawn(async move { login.finish(&waiter_cancel).await });

    assert!(matches!(
        handle.submit_callback_url("not a valid url"),
        Err(CallbackError::Invalid(_))
    ));
    assert!(matches!(
        handle.submit_callback_url(&format!(
            "ftp://127.0.0.1{}?code=fixture-code&state={state}",
            callback.path()
        )),
        Err(CallbackError::Invalid(_))
    ));

    let mut wrong_path = callback.clone();
    wrong_path.set_path("/callback/wrong");
    assert!(matches!(
        handle.submit_callback_url(wrong_path.as_str()),
        Err(CallbackError::Invalid(_))
    ));

    let missing_state = with_query_pairs(&callback, &[("code", "fixture-code")]);
    assert!(matches!(
        handle.submit_callback_url(missing_state.as_str()),
        Err(CallbackError::Invalid(_))
    ));

    let wrong_state = with_query_pairs(
        &callback,
        &[
            ("code", "fixture-code"),
            ("state", "wrong-state"),
            ("iss", f.server.base.as_str()),
        ],
    );
    assert!(matches!(
        handle.submit_callback_url(wrong_state.as_str()),
        Err(CallbackError::Invalid(_))
    ));

    let missing_code = with_query_pairs(
        &callback,
        &[("state", state.as_str()), ("iss", f.server.base.as_str())],
    );
    assert!(matches!(
        handle.submit_callback_url(missing_code.as_str()),
        Err(CallbackError::Invalid(_))
    ));

    let empty_code = with_query_pairs(
        &callback,
        &[
            ("code", ""),
            ("state", state.as_str()),
            ("iss", f.server.base.as_str()),
        ],
    );
    assert!(matches!(
        handle.submit_callback_url(empty_code.as_str()),
        Err(CallbackError::Invalid(_))
    ));

    let duplicate_state = with_query_pairs(
        &callback,
        &[
            ("code", "fixture-code"),
            ("state", state.as_str()),
            ("state", state.as_str()),
        ],
    );
    assert!(matches!(
        handle.submit_callback_url(duplicate_state.as_str()),
        Err(CallbackError::Invalid(_))
    ));

    let wrong_state_error = with_query_pairs(
        &callback,
        &[("error", "access_denied"), ("state", "wrong-state")],
    );
    assert!(matches!(
        handle.submit_callback_url(wrong_state_error.as_str()),
        Err(CallbackError::Invalid(_))
    ));

    assert_eq!(f.server.exchanges.load(Ordering::SeqCst), 0);
    assert!(!waiter.is_finished());

    let padded = format!("  {callback}\r\n");
    handle.submit_callback_url(&padded).unwrap();
    waiter.await.unwrap().unwrap();

    assert_eq!(f.server.exchanges.load(Ordering::SeqCst), 1);
    assert_eq!(f.store().status(), "authenticated");
    assert_eq!(
        f.store().access_token(&cancel).await.unwrap().as_deref(),
        Some("initial-token")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(f.token_path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    tiechui_plugin_api::private::open_read(&f.token_path()).unwrap();
}

#[tokio::test]
async fn single_consumption_rejects_duplicate_manual_and_loopback_callbacks() {
    let f = Fixture::new().await;
    let cancel = CancellationToken::new();
    let (login, callback) = f.begin().await;
    let handle = login.callback_handle();

    handle.submit_callback_url(callback.as_str()).unwrap();
    assert_eq!(
        handle.submit_callback_url(callback.as_str()),
        Err(CallbackError::Consumed)
    );
    login.finish(&cancel).await.unwrap();
    assert_eq!(
        handle.submit_callback_url(callback.as_str()),
        Err(CallbackError::Consumed)
    );
    assert!(reqwest::get(callback).await.is_err());
    assert_eq!(f.server.exchanges.load(Ordering::SeqCst), 1);

    let f2 = Fixture::new().await;
    let (login2, callback2) = f2.begin().await;
    let handle2 = login2.callback_handle();
    let (result, response) = tokio::join!(login2.finish(&cancel), reqwest::get(callback2.clone()));
    result.unwrap();
    assert!(response.unwrap().status().is_success());
    assert_eq!(
        handle2.submit_callback_url(callback2.as_str()),
        Err(CallbackError::Consumed)
    );
    assert_eq!(f2.server.exchanges.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn manual_callback_reports_oauth_error_and_issuer_mismatch() {
    let f = Fixture::new().await;
    let cancel = CancellationToken::new();
    let (login, callback) = f.begin().await;
    let state = callback
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let handle = login.callback_handle();
    let denied = with_query_pairs(
        &callback,
        &[
            ("state", state.as_str()),
            ("iss", f.server.base.as_str()),
            ("error", "access_denied"),
            ("error_description", "SECRET_LEAKED_CODE_98765"),
        ],
    );
    handle.submit_callback_url(denied.as_str()).unwrap();
    assert_eq!(
        handle.submit_callback_url(callback.as_str()),
        Err(CallbackError::Consumed)
    );
    let err = login.finish(&cancel).await.unwrap_err().0;
    assert!(err.contains("denied"), "{err}");
    assert!(err.contains("access_denied"), "{err}");
    assert!(
        !err.contains("SECRET_LEAKED_CODE_98765"),
        "error_description must never be echoed: {err}"
    );
    assert_eq!(f.server.exchanges.load(Ordering::SeqCst), 0);
    assert_eq!(f.store().status(), "logged_out");

    // Unknown error identifiers must not be echoed either.
    let f_unknown = Fixture::new().await;
    let (login_u, callback_u) = f_unknown.begin().await;
    let state_u = callback_u
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let unknown_err = with_query_pairs(
        &callback_u,
        &[
            ("state", state_u.as_str()),
            ("iss", f_unknown.server.base.as_str()),
            ("error", "SECRET_CODE_IN_ERROR_PARAM"),
        ],
    );
    login_u.submit_callback_url(unknown_err.as_str()).unwrap();
    let err = login_u.finish(&cancel).await.unwrap_err().0;
    assert!(err.contains("denied"), "{err}");
    assert!(!err.contains("SECRET_CODE_IN_ERROR_PARAM"), "{err}");

    // Issuer validation runs BEFORE handling error callbacks (manual and loopback).
    for (via_loopback, wrong_iss) in [
        (false, None),
        (false, Some("http://127.0.0.1:1")),
        (true, None),
        (true, Some("http://127.0.0.1:1")),
    ] {
        let f_iss = Fixture::new().await;
        let (login_i, callback_i) = f_iss.begin().await;
        let state_i = callback_i
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        let mut pairs = vec![("state", state_i.as_str()), ("error", "access_denied")];
        if let Some(iss) = wrong_iss {
            pairs.push(("iss", iss));
        }
        let forged_err = with_query_pairs(&callback_i, &pairs);
        let err = if via_loopback {
            let (res, _) = tokio::join!(login_i.finish(&cancel), reqwest::get(forged_err));
            res.unwrap_err().0
        } else {
            login_i.submit_callback_url(forged_err.as_str()).unwrap();
            login_i.finish(&cancel).await.unwrap_err().0
        };
        assert!(
            err.contains("issuer mismatch"),
            "via_loopback={via_loopback} wrong_iss={wrong_iss:?}: {err}"
        );
        assert_eq!(f_iss.server.exchanges.load(Ordering::SeqCst), 0);
    }

    let f2 = Fixture::new().await;
    let (login2, callback2) = f2.begin().await;
    let state2 = callback2
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let wrong_issuer = with_query_pairs(
        &callback2,
        &[
            ("code", "fixture-code"),
            ("state", state2.as_str()),
            ("iss", "http://127.0.0.1:1"),
        ],
    );
    login2.submit_callback_url(wrong_issuer.as_str()).unwrap();
    let err = login2.finish(&cancel).await.unwrap_err().0;
    assert!(err.contains("issuer mismatch"), "{err}");
    assert_eq!(f2.server.exchanges.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn manual_callback_binds_registered_endpoint_rejects_userinfo_fragment_and_oversized_url() {
    let f = Fixture::new().await;
    let cancel = CancellationToken::new();
    let (login, callback) = f.begin().await;
    let handle = login.callback_handle();
    let waiter_cancel = cancel.clone();
    let waiter = tokio::spawn(async move { login.finish(&waiter_cancel).await });

    let mut wrong_port = callback.clone();
    let other_port = callback.port().unwrap().wrapping_add(1).max(1025);
    wrong_port.set_port(Some(other_port)).unwrap();
    assert!(matches!(
        handle.submit_callback_url(wrong_port.as_str()),
        Err(CallbackError::Invalid(_))
    ));

    let mut wrong_host = callback.clone();
    wrong_host.set_host(Some("localhost")).unwrap();
    assert!(matches!(
        handle.submit_callback_url(wrong_host.as_str()),
        Err(CallbackError::Invalid(_))
    ));

    let mut wrong_scheme = callback.clone();
    wrong_scheme.set_scheme("https").unwrap();
    assert!(matches!(
        handle.submit_callback_url(wrong_scheme.as_str()),
        Err(CallbackError::Invalid(_))
    ));

    let mut with_userinfo = callback.clone();
    with_userinfo.set_username("alice").unwrap();
    with_userinfo.set_password(Some("secret")).unwrap();
    assert!(matches!(
        handle.submit_callback_url(with_userinfo.as_str()),
        Err(CallbackError::Invalid(_))
    ));

    let mut with_fragment = callback.clone();
    with_fragment.set_fragment(Some("frag"));
    assert!(matches!(
        handle.submit_callback_url(with_fragment.as_str()),
        Err(CallbackError::Invalid(_))
    ));

    let oversized = format!("{callback}&pad={}", "a".repeat(MAX_CALLBACK_URL_BYTES));
    assert!(matches!(
        handle.submit_callback_url(&oversized),
        Err(CallbackError::Invalid(_))
    ));

    // Many distinct extra query keys complete in linear time without triggering O(n^2).
    let mut many_keys = callback.clone();
    {
        let mut pairs = many_keys.query_pairs_mut();
        for idx in 0..800 {
            pairs.append_pair(&format!("k{idx}"), "1");
        }
    }
    assert!(many_keys.as_str().len() <= MAX_CALLBACK_URL_BYTES);
    handle.submit_callback_url(many_keys.as_str()).unwrap();
    waiter.await.unwrap().unwrap();
    assert_eq!(f.server.exchanges.load(Ordering::SeqCst), 1);
    tiechui_plugin_api::private::open_read(&f.token_path()).unwrap();
}

#[tokio::test]
async fn concurrent_manual_and_loopback_callbacks_consume_once_and_exchange_once() {
    let cancel = CancellationToken::new();
    for _ in 0..5 {
        let f = Fixture::new().await;
        let (login, callback) = f.begin().await;
        let handle = login.callback_handle();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));

        let finish_cancel = cancel.clone();
        let finish_task = tokio::spawn(async move { login.finish(&finish_cancel).await });

        let b1 = Arc::clone(&barrier);
        let manual_url = callback.to_string();
        let manual_task = tokio::spawn(async move {
            b1.wait().await;
            handle.submit_callback_url(&manual_url)
        });

        let b2 = Arc::clone(&barrier);
        let loopback_url = callback.clone();
        let loopback_task = tokio::spawn(async move {
            b2.wait().await;
            reqwest::get(loopback_url).await
        });

        let (finish_res, manual_res, loopback_res) =
            tokio::join!(finish_task, manual_task, loopback_task);
        finish_res.unwrap().unwrap();
        let manual_res = manual_res.unwrap();
        let loopback_res = loopback_res.unwrap();

        assert_eq!(f.server.exchanges.load(Ordering::SeqCst), 1);
        match manual_res {
            Ok(()) => {
                if let Ok(resp) = loopback_res {
                    assert_eq!(resp.status(), StatusCode::CONFLICT);
                }
            }
            Err(CallbackError::Consumed) => {
                assert!(loopback_res.unwrap().status().is_success());
            }
            Err(other) => panic!("unexpected manual result: {other:?}"),
        }
    }
}

#[tokio::test]
async fn cancelled_login_rejects_subsequent_manual_submissions_on_old_handle() {
    let f = Fixture::new().await;
    let (login, callback) = f.begin().await;
    let handle = login.callback_handle();
    let cancel = CancellationToken::new();
    let waiter_cancel = cancel.clone();
    let waiter = tokio::spawn(async move { login.finish(&waiter_cancel).await });

    cancel.cancel();
    let err = waiter.await.unwrap().unwrap_err().0;
    assert!(err.contains("aborted"), "{err}");
    assert!(handle.is_consumed());
    assert_eq!(
        handle.submit_callback_url(callback.as_str()),
        Err(CallbackError::Consumed)
    );
    assert_eq!(f.server.exchanges.load(Ordering::SeqCst), 0);
    assert_eq!(f.store().status(), "logged_out");
}
