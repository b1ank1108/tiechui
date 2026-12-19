use serde_json::Value;
use tiechui_protocol::{PlanSource, PlanStep, PlanStepStatus, SessionPlanView};

pub(crate) fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) fn from_entries(
    source: PlanSource,
    entries: &[Value],
    title_field: &str,
) -> Option<SessionPlanView> {
    let steps = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let status = match (source, entry["status"].as_str()?) {
                (PlanSource::Codex | PlanSource::Agy, "inProgress") => PlanStepStatus::InProgress,
                (PlanSource::Agy, "done") => PlanStepStatus::Completed,
                _ => serde_json::from_value(entry["status"].clone()).ok()?,
            };
            Some(PlanStep {
                id: text(&entry["id"]).unwrap_or_else(|| format!("p{}", index + 1)),
                title: text(&entry[title_field])?,
                status,
                active_form: text(&entry["activeForm"]),
                owner: None,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(SessionPlanView {
        source,
        agent_id: None,
        plan_id: None,
        explanation: None,
        steps,
        updated_at: tiechui_session::now_ms() as i64,
    })
}
