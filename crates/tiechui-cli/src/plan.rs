use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tiechui_plugin_api::{
    BranchView, Concurrency, Module, ModuleConfig, Registry, RuntimeEvent, RuntimeExtension,
    RuntimeOutput, Tool, ToolContext, ToolError, ToolOutput, async_trait,
    model::{ToolCall, ToolSpec},
    protocol::{PLAN_EVENT, PlanStep, PlanStepStatus, SessionPlanView},
};

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub(crate) fn plan_tool_spec() -> ToolSpec {
    ToolSpec {
        name: "set_plan".into(),
        description: "Publish or update the current session's structured task plan (shown in the floating status card across runtimes). Pass the full ordered list of steps with `title` and `status` (`pending`, `in_progress`, `completed`).".into(),
        input_schema: json!({
            "type": "object",
            "required": ["steps"],
            "properties": {
                "steps": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["title", "status"],
                        "properties": {
                            "id": { "type": "string" },
                            "title": { "type": "string" },
                            "status": {
                                "type": "string",
                                "enum": ["pending", "in_progress", "completed"]
                            },
                            "owner": { "type": "string" }
                        }
                    }
                },
                "note": { "type": "string" }
            }
        }),
    }
}

pub(crate) fn parse_plan_args(arguments: &Value) -> Result<SessionPlanView, String> {
    let raw_steps = arguments
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| "`steps` must be an array".to_owned())?;
    let mut steps = Vec::with_capacity(raw_steps.len());
    for (idx, item) in raw_steps.iter().enumerate() {
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("plan step {} is missing non-empty `title`", idx + 1))?
            .to_owned();
        let status = match item.get("status").and_then(Value::as_str) {
            Some("pending") => PlanStepStatus::Pending,
            Some("in_progress") => PlanStepStatus::InProgress,
            Some("completed") => PlanStepStatus::Completed,
            other => {
                return Err(format!(
                    "plan step {} has invalid `status`: {:?}",
                    idx + 1,
                    other
                ));
            }
        };
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("p{}", idx + 1));
        let owner = item
            .get("owner")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        steps.push(PlanStep {
            id,
            title,
            status,
            owner,
        });
    }
    Ok(SessionPlanView {
        steps,
        updated_at: now_ms(),
    })
}

fn plan_file_path(home: &Path, thread_id: &str) -> Option<PathBuf> {
    if thread_id.is_empty()
        || thread_id.contains(['/', '\\', '\0'])
        || thread_id == "."
        || thread_id == ".."
    {
        return None;
    }
    Some(home.join("state/plans").join(format!("{thread_id}.json")))
}

pub(crate) fn save_persisted_plan(
    home: &Path,
    thread_id: &str,
    plan: &SessionPlanView,
) -> Result<(), String> {
    let Some(target) = plan_file_path(home, thread_id) else {
        return Err(format!("invalid thread_id '{thread_id}'"));
    };
    if let Some(parent) = target.parent() {
        tiechui_config::private::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = target.with_extension(format!("tmp.{}", std::process::id()));
    let bytes = serde_json::to_vec(plan).map_err(|e| e.to_string())?;
    fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, &target).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}

pub(crate) fn load_persisted_plan(home: &Path, thread_id: &str) -> Option<SessionPlanView> {
    let path = plan_file_path(home, thread_id)?;
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[derive(Default)]
struct PlanState {
    latest: Option<SessionPlanView>,
    revision: u64,
    emitted: Option<u64>,
}

struct PlanService {
    state: Mutex<PlanState>,
}

struct SetPlanTool {
    service: Arc<PlanService>,
    spec: ToolSpec,
}

#[async_trait]
impl Tool for SetPlanTool {
    fn source(&self) -> Option<String> {
        Some("Built-in tools".into())
    }

    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn concurrency(&self, _: &Value) -> Concurrency {
        Concurrency::Shared
    }

    async fn run(&self, call: ToolCall, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let view = parse_plan_args(&call.arguments).map_err(ToolError)?;
        let data = json!(&view);
        (ctx.append_entry)(tiechui_plugin_api::tools::CustomSessionEntry {
            kind: PLAN_EVENT.into(),
            data: data.clone(),
        })?;
        {
            let mut state = self.service.state.lock().unwrap_or_else(|e| e.into_inner());
            state.latest = Some(view.clone());
            state.revision = state.revision.wrapping_add(1);
        }
        let completed = view
            .steps
            .iter()
            .filter(|s| s.status == PlanStepStatus::Completed)
            .count();
        Ok(ToolOutput {
            structured_content: Some(data),
            ..ToolOutput::text(format!(
                "Plan updated: {completed}/{} steps completed.",
                view.steps.len()
            ))
        })
    }
}

impl RuntimeExtension for PlanService {
    fn event(&self, event: &RuntimeEvent, branch: &BranchView) -> Result<RuntimeOutput, ToolError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            event,
            RuntimeEvent::Restore { .. } | RuntimeEvent::Fork { .. }
        ) {
            state.latest = branch
                .entries
                .iter()
                .rev()
                .filter_map(|entry| entry.custom.as_ref())
                .find_map(|(kind, data)| {
                    (kind == PLAN_EVENT)
                        .then(|| serde_json::from_value::<SessionPlanView>(data.clone()).ok())
                        .flatten()
                });
            state.revision = state.revision.wrapping_add(1);
            state.emitted = None;
        }
        let mut events = Vec::new();
        if state.emitted != Some(state.revision)
            && let Some(plan) = state.latest.as_ref()
        {
            events.push((PLAN_EVENT.into(), json!(plan)));
            state.emitted = Some(state.revision);
        }
        Ok(RuntimeOutput {
            entries: Vec::new(),
            events,
        })
    }
}

pub(crate) struct PlanModule;

impl Module for PlanModule {
    fn id(&self) -> &str {
        "plan"
    }

    fn register(&self, registry: &mut Registry, _: &ModuleConfig) -> Result<(), ToolError> {
        let service = Arc::new(PlanService {
            state: Mutex::new(PlanState::default()),
        });
        registry.register_runtime(service.clone());
        registry.register_tool(Arc::new(SetPlanTool {
            service,
            spec: plan_tool_spec(),
        }))
    }
}
