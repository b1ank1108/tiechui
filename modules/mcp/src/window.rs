#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rmcp::model::*;
use rmcp::service::{NotificationContext, RequestContext};
use rmcp::transport::streamable_http_server::StreamableHttpService;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::{ErrorData, Peer, RoleServer, ServerHandler};
use tiechui_plugin_api::serde_json::{self, json};
use tiechui_plugin_api::tools::ToolSource;
use tiechui_plugin_api::{CancellationToken, McpOrigin, McpServerConfig, McpServerDefinition};

use crate::{DeclineElicitation, McpModule, ServerState, ServerStatus};

#[derive(Clone)]
struct DynamicServer {
    tools: Arc<RwLock<Vec<rmcp::model::Tool>>>,
    peer: Arc<RwLock<Option<Peer<RoleServer>>>>,
}

impl DynamicServer {
    fn new(initial: Vec<rmcp::model::Tool>) -> Self {
        Self {
            tools: Arc::new(RwLock::new(initial)),
            peer: Arc::new(RwLock::new(None)),
        }
    }

    async fn replace_tools_and_notify(&self, next: Vec<rmcp::model::Tool>) {
        *self.tools.write().unwrap() = next;
        let peer = self.peer.read().unwrap().clone().expect("peer initialized");
        peer.notify_tool_list_changed().await.unwrap();
    }
}

impl ServerHandler for DynamicServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .build(),
        )
    }

    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        *self.peer.write().unwrap() = Some(context.peer);
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = self.tools.read().unwrap().clone();
        Ok(serde_json::from_value(json!({ "tools": tools })).unwrap())
    }
}

fn make_rmcp_tool(name: &str, desc: &str) -> rmcp::model::Tool {
    serde_json::from_value(json!({
        "name": name,
        "description": desc,
        "inputSchema": {"type": "object", "properties": {}}
    }))
    .unwrap()
}

async fn spawn_http_server(server: DynamicServer) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let service = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(LocalSessionManager::default()),
        Default::default(),
    );
    let handle = tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().nest_service("/mcp", service))
            .await
            .unwrap();
    });
    (format!("http://{addr}/mcp"), handle)
}

fn http_definition(name: &str, url: String) -> McpServerDefinition {
    McpServerDefinition {
        name: name.into(),
        origin: McpOrigin::Extension("test".into()),
        config: McpServerConfig {
            url: Some(url),
            ..Default::default()
        },
    }
}

fn server_status<'a>(statuses: &'a [ServerStatus], name: &str) -> Option<&'a ServerStatus> {
    statuses.iter().find(|status| status.name == name)
}

fn tool_names(module: &McpModule) -> Vec<String> {
    module
        .tools()
        .into_iter()
        .map(|tool| tool.spec().name.clone())
        .collect()
}

#[tokio::test]
async fn hot_add_disconnect_reconnect_and_remove_leave_siblings_intact() {
    let srv_a = DynamicServer::new(vec![make_rmcp_tool("alpha", "Alpha tool")]);
    let srv_b = DynamicServer::new(vec![
        make_rmcp_tool("beta_one", "Beta one"),
        make_rmcp_tool("beta_two", "Beta two"),
    ]);
    let (url_a, handle_a) = spawn_http_server(srv_a).await;
    let (url_b, handle_b) = spawn_http_server(srv_b).await;

    let cancel = CancellationToken::new();
    let elicitation = Arc::new(DeclineElicitation);
    let module = McpModule::start(
        vec![http_definition("alpha_srv", url_a)],
        Path::new("."),
        true,
        cancel.clone(),
        elicitation.clone(),
    );
    module.wait_for_startup(cancel.clone()).await;

    let st1 = module.statuses();
    assert_eq!(
        server_status(&st1, "alpha_srv").map(|s| &s.state),
        Some(&ServerState::Ready)
    );
    assert_eq!(tool_names(&module), vec!["mcp__alpha_srv__alpha"]);

    assert!(module.add_server(
        http_definition("beta_srv", url_b.clone()),
        Path::new("."),
        true,
        elicitation.clone(),
    ));
    assert!(!module.add_server(
        http_definition("beta_srv", url_b.clone()),
        Path::new("."),
        true,
        elicitation.clone(),
    ));
    module.wait_for_startup(cancel.clone()).await;

    let st2 = module.statuses();
    assert_eq!(
        server_status(&st2, "alpha_srv").map(|s| &s.state),
        Some(&ServerState::Ready)
    );
    assert_eq!(
        server_status(&st2, "beta_srv").map(|s| (&s.state, s.tools.len())),
        Some((&ServerState::Ready, 2))
    );
    assert_eq!(module.tools().len(), 3);

    assert!(module.disconnect_server("beta_srv"));
    assert!(!module.disconnect_server("nonexistent"));
    let st3 = module.statuses();
    assert_eq!(
        server_status(&st3, "alpha_srv").map(|s| &s.state),
        Some(&ServerState::Ready)
    );
    assert_eq!(
        server_status(&st3, "beta_srv").map(|s| (&s.state, s.tools.len())),
        Some((&ServerState::Stopped, 0))
    );
    assert_eq!(tool_names(&module), vec!["mcp__alpha_srv__alpha"]);

    assert!(module.add_server(
        http_definition("beta_srv", url_b),
        Path::new("."),
        true,
        elicitation,
    ));
    module.wait_for_startup(cancel.clone()).await;
    let st4 = module.statuses();
    assert_eq!(
        server_status(&st4, "beta_srv").map(|s| &s.state),
        Some(&ServerState::Ready)
    );
    assert_eq!(module.tools().len(), 3);

    assert!(module.remove_server("beta_srv"));
    assert!(!module.remove_server("beta_srv"));
    let st5 = module.statuses();
    assert!(server_status(&st5, "beta_srv").is_none());
    assert_eq!(
        server_status(&st5, "alpha_srv").map(|s| &s.state),
        Some(&ServerState::Ready)
    );
    assert_eq!(tool_names(&module), vec!["mcp__alpha_srv__alpha"]);

    cancel.cancel();
    handle_a.abort();
    handle_b.abort();
}

#[tokio::test]
async fn tool_list_changed_notification_updates_live_tools_in_place() {
    let server = DynamicServer::new(vec![
        make_rmcp_tool("keep", "Keep v1"),
        make_rmcp_tool("drop_me", "Will vanish"),
    ]);
    let (url, handle) = spawn_http_server(server.clone()).await;
    let cancel = CancellationToken::new();
    let mut def = http_definition("dyn_srv", url);
    def.config.disabled_tools = vec!["blocked".into()];

    let module = McpModule::start(
        vec![def],
        Path::new("."),
        true,
        cancel.clone(),
        Arc::new(DeclineElicitation),
    );
    module.wait_for_startup(cancel.clone()).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while server.peer.read().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let st_before = module.statuses();
    assert_eq!(
        server_status(&st_before, "dyn_srv").map(|s| &s.state),
        Some(&ServerState::Ready)
    );
    assert_eq!(module.tools().len(), 2);

    server
        .replace_tools_and_notify(vec![
            make_rmcp_tool("keep", "Keep v2"),
            make_rmcp_tool("added", "Newly exposed"),
            make_rmcp_tool("blocked", "Filtered out by disabled_tools"),
        ])
        .await;

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if module
                .tools()
                .iter()
                .any(|tool| tool.spec().name == "mcp__dyn_srv__added")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let st_after = module.statuses();
    assert_eq!(
        server_status(&st_after, "dyn_srv").map(|s| &s.state),
        Some(&ServerState::Ready)
    );
    let tools = module.tools();
    assert_eq!(tools.len(), 2);
    let keep = tools
        .iter()
        .find(|tool| tool.spec().name == "mcp__dyn_srv__keep")
        .unwrap();
    assert_eq!(keep.spec().description, "Keep v2");
    assert!(
        tools
            .iter()
            .any(|tool| tool.spec().name == "mcp__dyn_srv__added")
    );
    assert!(
        !tools
            .iter()
            .any(|tool| tool.spec().name == "mcp__dyn_srv__drop_me")
    );
    assert!(
        !tools
            .iter()
            .any(|tool| tool.spec().name == "mcp__dyn_srv__blocked")
    );

    cancel.cancel();
    handle.abort();
}
