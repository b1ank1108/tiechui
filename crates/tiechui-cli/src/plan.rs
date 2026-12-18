use std::sync::Arc;

use serde_json::{Value, json};
use tiechui_plugin_api::{
    Concurrency, Module, ModuleConfig, Registry, Tool, ToolContext, ToolError, ToolOutput,
    async_trait,
    model::{ToolCall, ToolSpec},
    protocol::{PLAN_EVENT, PlanSource, PlanStep, PlanStepStatus, SessionPlanView},
};

pub(crate) fn plan_tool_spec() -> ToolSpec {
    ToolSpec {
        name: "set_plan".into(),
        description: "Replace the session checklist with the full ordered steps. Use active_form for the current action. Send an empty list to retract the plan.".into(),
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
                                "enum": ["pending", "in_progress", "completed", "skipped", "failed"]
                            },
                            "active_form": { "type": "string" },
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
        let title = text(&item["title"])
            .ok_or_else(|| format!("plan step {} is missing non-empty `title`", idx + 1))?;
        let status = serde_json::from_value(item["status"].clone())
            .map_err(|err| format!("plan step {} has invalid `status`: {err}", idx + 1))?;
        steps.push(PlanStep {
            id: text(&item["id"]).unwrap_or_else(|| format!("p{}", idx + 1)),
            title,
            status,
            active_form: text(&item["active_form"]),
            owner: text(&item["owner"]),
        });
    }
    Ok(SessionPlanView {
        source: PlanSource::SetPlan,
        agent_id: None,
        plan_id: None,
        explanation: text(&arguments["note"]),
        steps,
        updated_at: tiechui_session::now_ms() as i64,
    })
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) fn plan_summary(plan: &SessionPlanView) -> String {
    let completed = plan
        .steps
        .iter()
        .filter(|s| s.status == PlanStepStatus::Completed)
        .count();
    format!(
        "Plan updated: {completed}/{} steps completed.",
        plan.steps.len()
    )
}

struct SetPlanTool {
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
        Ok(ToolOutput {
            structured_content: Some(data),
            ..ToolOutput::text(plan_summary(&view))
        })
    }
}

pub(crate) struct PlanModule;

impl Module for PlanModule {
    fn id(&self) -> &str {
        "plan"
    }

    fn register(&self, registry: &mut Registry, _: &ModuleConfig) -> Result<(), ToolError> {
        registry.register_tool(Arc::new(SetPlanTool {
            spec: plan_tool_spec(),
        }))
    }
}
