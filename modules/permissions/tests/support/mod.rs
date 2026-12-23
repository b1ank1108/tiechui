use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tiechui_module_api::{
    BeforeToolCall, CancellationToken, ModuleConfig, PermissionAction, PermissionRule, Registry,
    ToolContext, ToolError, async_trait,
    model::ToolCall,
    protocol::{SessionEpoch, ThreadId, TurnId},
    serde_json::json,
    tools::ExecutionScope,
};
use tiechui_module_permissions::{
    ApprovalDecision, ApprovalRequest, ApprovalRequester, PermissionsModule,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Decision {
    Allow = 0,
    Ask = 1,
    Deny = 2,
    Error = 3,
}

pub fn permissive_rules() -> Vec<PermissionRule> {
    vec![PermissionRule {
        surface: "*".into(),
        pattern: "*".into(),
        action: PermissionAction::Allow,
        reason: None,
    }]
}

struct RecordingRequester {
    asked: AtomicBool,
    last_surface: Mutex<Option<String>>,
}

impl RecordingRequester {
    fn new() -> Self {
        Self {
            asked: AtomicBool::new(false),
            last_surface: Mutex::new(None),
        }
    }

    fn reset(&self) {
        self.asked.store(false, Ordering::SeqCst);
        *self.last_surface.lock().expect("last_surface lock") = None;
    }

    fn was_asked(&self) -> bool {
        self.asked.load(Ordering::SeqCst)
    }

    fn last_surface(&self) -> Option<String> {
        self.last_surface.lock().expect("last_surface lock").clone()
    }
}

#[async_trait]
impl ApprovalRequester for RecordingRequester {
    async fn request(
        &self,
        req: ApprovalRequest,
        _: CancellationToken,
    ) -> Result<ApprovalDecision, ToolError> {
        self.asked.store(true, Ordering::SeqCst);
        *self.last_surface.lock().expect("last_surface lock") = Some(req.surface);
        Ok(ApprovalDecision::Deny {
            reason: Some("probe-ask".into()),
        })
    }
}

/// The canonical path without Windows' `\\?\` prefix, as sessions spell their cwd.
pub fn canonical(path: &Path) -> PathBuf {
    let path = path.canonicalize().expect("canonicalize path");
    match path.to_string_lossy().strip_prefix(r"\\?\") {
        Some(plain) => plain.into(),
        None => path,
    }
}

pub struct Harness {
    cwd: PathBuf,
    rt: tokio::runtime::Runtime,
    requester: Arc<RecordingRequester>,
    registry: Registry,
    seq: AtomicU64,
}

impl Harness {
    pub fn in_roots(cwd: PathBuf, home: PathBuf, rules: Option<Vec<PermissionRule>>) -> Self {
        let cwd = canonical(&cwd);
        let home = canonical(&home);
        let requester = Arc::new(RecordingRequester::new());
        let module = PermissionsModule::with_requester(cwd.clone(), home, requester.clone());
        let mut config = ModuleConfig::default();
        config.permissions.rules = rules;
        let registry = Registry::from_modules(&[&module], &config).expect("register permissions");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        Self {
            cwd,
            rt,
            requester,
            registry,
            seq: AtomicU64::new(1),
        }
    }

    fn ctx(&self, cwd: &Path) -> ToolContext {
        let id = self.seq.fetch_add(1, Ordering::Relaxed);
        ToolContext {
            invoker: None,
            branch: Arc::new(vec![]),
            parent_session: None,
            cwd: cwd.to_path_buf(),
            cancel: CancellationToken::new(),
            updates: Arc::new(|_| {}),
            append_entry: Arc::new(|_| Ok(())),
            epoch: SessionEpoch(0),
            scope: ExecutionScope {
                thread_id: ThreadId(format!("t-{id}")),
                turn_id: TurnId("turn".into()),
            },
            origin: Default::default(),
        }
    }

    pub fn classify(&self, command: &str) -> (Decision, Option<String>) {
        self.requester.reset();
        let call = ToolCall {
            id: "c".into(),
            name: "bash".into(),
            arguments: json!({ "command": command }),
            opaque: None,
        };
        let result = self.rt.block_on(
            self.registry.interceptors()[0]
                .interceptor
                .before(&call, self.ctx(&self.cwd)),
        );
        match result {
            Ok(BeforeToolCall::Allow | BeforeToolCall::Rewrite(_)) => (Decision::Allow, None),
            Ok(BeforeToolCall::Deny(_)) => {
                if self.requester.was_asked() {
                    (Decision::Ask, self.requester.last_surface())
                } else {
                    (Decision::Deny, None)
                }
            }
            Err(_) => (Decision::Error, None),
        }
    }
}
