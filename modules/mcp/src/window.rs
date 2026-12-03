//! Live MCP server and tool inventory snapshots for prefix-window coordination.

use std::collections::{BTreeMap, BTreeSet};

use tiechui_plugin_api::serde_json::Value;
use tiechui_plugin_api::tools::ToolSource;

use crate::{McpModule, ServerState};

pub const MCP_SERVER_SOURCE_PREFIX: &str = "MCP server:";
pub const MCP_RESOURCES_SOURCE: &str = "MCP resources";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolSnapshot {
    pub name: String,
    pub server: String,
    pub description: String,
    pub input_schema: Value,
    pub read_only: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpInventorySnapshot {
    pub servers: BTreeMap<String, ServerState>,
    pub tools: BTreeMap<String, McpToolSnapshot>,
    pub has_resources: bool,
}

impl McpInventorySnapshot {
    pub fn server_state(&self, server: &str) -> Option<&ServerState> {
        self.servers.get(server)
    }

    pub fn ready_servers(&self) -> Vec<&str> {
        self.servers
            .iter()
            .filter_map(|(name, state)| (*state == ServerState::Ready).then_some(name.as_str()))
            .collect()
    }

    pub fn unavailable_servers(&self) -> Vec<&str> {
        self.servers
            .iter()
            .filter_map(|(name, state)| is_unavailable_state(state).then_some(name.as_str()))
            .collect()
    }

    pub fn live_servers(&self) -> BTreeSet<String> {
        self.tools
            .values()
            .map(|tool| tool.server.clone())
            .collect()
    }

    pub fn tools_for_server(&self, server: &str) -> Vec<&McpToolSnapshot> {
        self.tools
            .values()
            .filter(|tool| tool.server == server)
            .collect()
    }

    pub fn is_server_unavailable(&self, server: &str) -> bool {
        let state_unavailable = self.servers.get(server).is_none_or(is_unavailable_state);
        state_unavailable && self.tools.values().all(|tool| tool.server != server)
    }
}

fn is_unavailable_state(state: &ServerState) -> bool {
    matches!(
        state,
        ServerState::Disabled | ServerState::Failed | ServerState::Stopped
    )
}

pub fn parse_mcp_server_source(source: &str) -> Option<&str> {
    let rest = source.strip_prefix(MCP_SERVER_SOURCE_PREFIX)?;
    let trimmed = rest.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

pub fn parse_mcp_server_tool_name(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    (!server.is_empty() && !tool.is_empty()).then_some(server)
}

pub(crate) fn capture_inventory(module: &McpModule) -> McpInventorySnapshot {
    let (servers, has_resources) = {
        let guard = module
            .inner
            .servers
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let servers = guard
            .iter()
            .map(|(name, server)| (name.clone(), server.status.state.clone()))
            .collect();
        let has_resources = guard
            .values()
            .any(|server| (server.peer.is_some() || server.lazy.is_some()) && server.resources);
        (servers, has_resources)
    };
    let mut tools = BTreeMap::new();
    for tool in module.tools() {
        let Some(server) = tool
            .source()
            .as_deref()
            .and_then(parse_mcp_server_source)
            .map(str::to_owned)
        else {
            continue;
        };
        let spec = tool.spec();
        tools.insert(
            spec.name.clone(),
            McpToolSnapshot {
                name: spec.name.clone(),
                server,
                description: spec.description.clone(),
                input_schema: spec.input_schema.clone(),
                read_only: tool.read_only(),
            },
        );
    }
    McpInventorySnapshot {
        servers,
        tools,
        has_resources,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, RwLock};
    use std::time::Duration;

    use rmcp::model::*;
    use rmcp::service::{NotificationContext, RequestContext};
    use rmcp::transport::streamable_http_server::StreamableHttpService;
    use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
    use rmcp::{ErrorData, Peer, RoleServer, ServerHandler};
    use tiechui_plugin_api::serde_json::{self, json};
    use tiechui_plugin_api::{CancellationToken, McpOrigin, McpServerConfig, McpServerDefinition};

    use super::*;
    use crate::DeclineElicitation;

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

    #[test]
    fn parses_mcp_server_sources_and_tool_names() {
        assert_eq!(parse_mcp_server_source("MCP server: alpha"), Some("alpha"));
        assert_eq!(
            parse_mcp_server_source("MCP server:  my-srv  "),
            Some("my-srv")
        );
        assert_eq!(parse_mcp_server_source("MCP server:   "), None);
        assert_eq!(parse_mcp_server_source("MCP resources"), None);
        assert_eq!(parse_mcp_server_source("builtin"), None);

        assert_eq!(
            parse_mcp_server_tool_name("mcp__alpha__ping"),
            Some("alpha")
        );
        assert_eq!(
            parse_mcp_server_tool_name("mcp__srv__nested__tool"),
            Some("srv")
        );
        assert_eq!(parse_mcp_server_tool_name("mcp____tool"), None);
        assert_eq!(parse_mcp_server_tool_name("mcp__srv__"), None);
        assert_eq!(parse_mcp_server_tool_name("read"), None);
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

        let snap1 = module.inventory_snapshot();
        assert_eq!(snap1.ready_servers(), vec!["alpha_srv"]);
        assert_eq!(snap1.tools.len(), 1);
        assert!(snap1.tools.contains_key("mcp__alpha_srv__alpha"));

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

        let snap2 = module.inventory_snapshot();
        assert_eq!(snap2.ready_servers(), vec!["alpha_srv", "beta_srv"]);
        assert_eq!(snap2.tools_for_server("beta_srv").len(), 2);
        assert_eq!(snap2.tools.len(), 3);

        assert!(module.disconnect_server("beta_srv"));
        assert!(!module.disconnect_server("nonexistent"));
        let snap3 = module.inventory_snapshot();
        assert_eq!(snap3.server_state("alpha_srv"), Some(&ServerState::Ready));
        assert_eq!(snap3.server_state("beta_srv"), Some(&ServerState::Stopped));
        assert!(snap3.is_server_unavailable("beta_srv"));
        assert!(!snap3.is_server_unavailable("alpha_srv"));
        assert_eq!(snap3.live_servers(), BTreeSet::from(["alpha_srv".into()]));
        assert_eq!(module.tools().len(), 1);
        assert_eq!(module.tools()[0].spec().name, "mcp__alpha_srv__alpha");

        assert!(module.add_server(
            http_definition("beta_srv", url_b),
            Path::new("."),
            true,
            elicitation,
        ));
        module.wait_for_startup(cancel.clone()).await;
        let snap4 = module.inventory_snapshot();
        assert_eq!(snap4.server_state("beta_srv"), Some(&ServerState::Ready));
        assert_eq!(snap4.tools.len(), 3);

        assert!(module.remove_server("beta_srv"));
        assert!(!module.remove_server("beta_srv"));
        let snap5 = module.inventory_snapshot();
        assert_eq!(snap5.server_state("beta_srv"), None);
        assert!(snap5.is_server_unavailable("beta_srv"));
        assert_eq!(snap5.ready_servers(), vec!["alpha_srv"]);
        assert_eq!(module.tools().len(), 1);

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

        let before = module.inventory_snapshot();
        assert_eq!(before.server_state("dyn_srv"), Some(&ServerState::Ready));
        assert_eq!(before.tools.len(), 2);

        server
            .replace_tools_and_notify(vec![
                make_rmcp_tool("keep", "Keep v2"),
                make_rmcp_tool("added", "Newly exposed"),
                make_rmcp_tool("blocked", "Filtered out by disabled_tools"),
            ])
            .await;

        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let snap = module.inventory_snapshot();
                if snap.tools.contains_key("mcp__dyn_srv__added") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let after = module.inventory_snapshot();
        assert_eq!(after.server_state("dyn_srv"), Some(&ServerState::Ready));
        assert_eq!(after.tools.len(), 2);
        assert_eq!(after.tools["mcp__dyn_srv__keep"].description, "Keep v2");
        assert!(after.tools.contains_key("mcp__dyn_srv__added"));
        assert!(!after.tools.contains_key("mcp__dyn_srv__drop_me"));
        assert!(!after.tools.contains_key("mcp__dyn_srv__blocked"));

        cancel.cancel();
        handle.abort();
    }
}
