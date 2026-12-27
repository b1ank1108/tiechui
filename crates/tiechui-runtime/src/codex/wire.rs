//! The parts of the `codex app-server` JSON-RPC protocol (schema of 0.177.3, recordings of
//! 0.156.1) the driver speaks. Only what it reads or sends is declared; everything else in a
//! frame is ignored, so a newer Codex adding fields does not break it.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tiechui_protocol::InputContent;

pub fn initialize_params() -> Value {
    json!({
        "clientInfo": {
            "name": "tiechui",
            "title": "Tiechui",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "capabilities": {
            "experimentalApi": true,
            "optOutNotificationMethods": ["turn/diff/updated"],
        },
    })
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadParams<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<&'a str>,
    pub cwd: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<&'a str>,
    pub approval_policy: &'static str,
    pub approvals_reviewer: &'static str,
    pub sandbox: &'static str,
    /// `thread/resume` only: the history stays in Codex, the session file has its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclude_turns: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadForkParams<'a> {
    pub thread_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_turn_id: Option<&'a str>,
    pub exclude_turns: bool,
    pub config: Value,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum ThreadUnsubscribeResponse {
    Unsubscribed,
    NotLoaded,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadRevertParams<'a> {
    pub thread_id: &'a str,
    pub before_turn_id: &'a str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnStartParams<'a> {
    pub thread_id: &'a str,
    pub input: Vec<Value>,
    pub cwd: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<&'a str>,
    pub approval_policy: &'static str,
    pub approvals_reviewer: &'static str,
    pub sandbox_policy: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<&'a str>,
    pub summary: &'static str,
}

pub fn user_input(content: &[InputContent]) -> Vec<Value> {
    content
        .iter()
        .filter_map(|part| match part {
            InputContent::Text { text } => {
                Some(json!({"type": "text", "text": text, "text_elements": []}))
            }
            InputContent::Image { mime_type, data } => {
                Some(json!({"type": "image", "url": format!("data:{mime_type};base64,{data}")}))
            }
            InputContent::ImageRef { .. } => None,
        })
        .collect()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadResponse {
    pub thread: Thread,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub model_provider: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Thread {
    pub id: String,
    #[serde(default)]
    pub history_mode: HistoryMode,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HistoryMode {
    #[default]
    Legacy,
    Paginated,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSettingsUpdated {
    pub thread_id: String,
    pub thread_settings: ThreadSettings,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSettings {
    pub effort: Option<String>,
    pub service_tier: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPage {
    #[serde(default)]
    pub data: Vec<Model>,
    #[serde(default)]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub id: String,
    /// The slug `turn/start` takes; the same as `id` in every catalogue seen so far.
    pub model: String,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub is_default: bool,
    #[serde(default)]
    pub supported_reasoning_efforts: Vec<EffortOption>,
    #[serde(default)]
    pub default_reasoning_effort: Option<String>,
    #[serde(default)]
    pub service_tiers: Vec<ServiceTier>,
    pub default_service_tier: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EffortOption {
    pub reasoning_effort: String,
    pub label: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ServiceTier {
    pub id: String,
    pub name: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SkillList {
    #[serde(default)]
    pub data: Vec<SkillRoot>,
}

#[derive(Debug, Deserialize)]
pub struct SkillRoot {
    #[serde(default)]
    pub skills: Vec<Skill>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Skill {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub short_description: Option<String>,
    #[serde(default)]
    pub interface: Option<SkillInterface>,
    pub enabled: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillInterface {
    #[serde(default)]
    pub short_description: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct TurnResponse {
    pub turn: TurnBody,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnNotification {
    pub thread_id: String,
    pub turn: TurnBody,
}

#[derive(Debug, Deserialize)]
pub struct TurnBody {
    pub id: String,
    /// The items Codex lists for a finished turn (summary view).
    #[serde(default)]
    pub items: Vec<Value>,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub error: Option<TurnError>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexErrorInfo {
    pub kind: Option<String>,
    pub http_status_code: Option<u16>,
}

impl CodexErrorInfo {
    fn from_value(value: &Value) -> Self {
        match value {
            Value::String(kind) => Self {
                kind: Some(kind.clone()),
                http_status_code: None,
            },
            Value::Object(map) if map.len() == 1 => match map.iter().next() {
                Some((kind, body)) => Self {
                    kind: Some(kind.clone()),
                    http_status_code: body
                        .get("httpStatusCode")
                        .and_then(Value::as_u64)
                        .and_then(|code| u16::try_from(code).ok()),
                },
                None => Self::default(),
            },
            _ => Self::default(),
        }
    }
}

impl<'de> Deserialize<'de> for CodexErrorInfo {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Ok(Self::from_value(&value))
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnError {
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub codex_error_info: Option<CodexErrorInfo>,
    #[serde(default)]
    pub additional_details: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorNotification {
    pub error: TurnError,
    #[serde(default)]
    pub will_retry: bool,
    pub thread_id: String,
    pub turn_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitsNotification {
    pub rate_limits: RateLimitSnapshot,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitsResponse {
    pub rate_limits: RateLimitSnapshot,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitSnapshot {
    #[serde(default)]
    pub limit_id: Option<String>,
    #[serde(default)]
    pub primary: Option<RateLimitWindow>,
    #[serde(default)]
    pub secondary: Option<RateLimitWindow>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitWindow {
    pub used_percent: f64,
    #[serde(default, deserialize_with = "deserialize_tolerant_u64")]
    pub window_duration_mins: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_tolerant_u64")]
    pub resets_at: Option<u64>,
}

fn parse_non_negative_i64(value: &Value) -> Option<i64> {
    value.as_i64().filter(|&n| n >= 0)
}

fn parse_u64(value: &Value) -> Option<u64> {
    value.as_u64()
}

fn deserialize_tolerant_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(parse_non_negative_i64))
}

fn deserialize_tolerant_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(parse_u64))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ItemTiming {
    #[serde(deserialize_with = "deserialize_tolerant_i64")]
    pub started_at_ms: Option<i64>,
    #[serde(deserialize_with = "deserialize_tolerant_i64")]
    pub completed_at_ms: Option<i64>,
}

impl ItemTiming {
    pub fn from_value(item: &Value) -> Self {
        Self {
            started_at_ms: parse_non_negative_i64(&item["startedAtMs"]),
            completed_at_ms: parse_non_negative_i64(&item["completedAtMs"]),
        }
    }

    pub fn merge(self, started: Option<i64>, completed: Option<i64>) -> Self {
        Self {
            started_at_ms: self.started_at_ms.or(started),
            completed_at_ms: self.completed_at_ms.or(completed),
        }
    }

    pub fn elapsed_ms(&self) -> Option<u64> {
        let (start, end) = (self.started_at_ms?, self.completed_at_ms?);
        if start < 0 || end < start {
            return None;
        }
        Some((end - start) as u64)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemNotification {
    pub thread_id: String,
    #[serde(default)]
    pub turn_id: Option<String>,
    pub item: Value,
    #[serde(default, deserialize_with = "deserialize_tolerant_i64")]
    pub started_at_ms: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_tolerant_i64")]
    pub completed_at_ms: Option<i64>,
}

impl ItemNotification {
    pub fn timing(&self) -> ItemTiming {
        ItemTiming::from_value(&self.item).merge(self.started_at_ms, self.completed_at_ms)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeltaNotification {
    pub thread_id: String,
    pub item_id: String,
    #[serde(default)]
    pub delta: String,
    #[serde(default)]
    pub summary_index: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub explanation: Option<String>,
    pub plan: Vec<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub token_usage: ThreadTokenUsage,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadTokenUsage {
    pub last: Breakdown,
    pub total: Breakdown,
    #[serde(default)]
    pub model_context_window: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Breakdown {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_output_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedNotification {
    pub request_id: Value,
    #[serde(default)]
    pub thread_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusNotification {
    pub thread_id: String,
    pub status: Status,
}

#[derive(Debug, Deserialize)]
pub struct Status {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(rename = "activeFlags", default)]
    pub active_flags: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SleepItem {
    pub id: String,
    pub duration_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadClosedNotification {
    pub thread_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpStartupStatusNotification {
    #[serde(default)]
    pub thread_id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub status: String,
    #[serde(default, deserialize_with = "deserialize_tolerant_u64")]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AgentMessageItem {
    pub id: String,
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Deserialize)]
pub struct ReasoningItem {
    pub id: String,
    #[serde(default)]
    pub summary: Vec<String>,
    #[serde(default)]
    pub content: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandItem {
    pub id: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub command_actions: Vec<CommandAction>,
    #[serde(default)]
    pub aggregated_output: Option<String>,
    #[serde(default)]
    pub exit_code: Option<i64>,
    #[serde(default)]
    pub status: String,
    #[serde(default, deserialize_with = "deserialize_tolerant_u64")]
    pub duration_ms: Option<u64>,
    #[serde(flatten)]
    pub timing: ItemTiming,
}

impl CommandItem {
    pub fn effective_duration_ms(&self) -> Option<u64> {
        self.duration_ms.or_else(|| self.timing.elapsed_ms())
    }
}

#[derive(Debug, Deserialize)]
pub struct CommandAction {
    #[serde(default)]
    pub command: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct FileChangeItem {
    pub id: String,
    #[serde(default)]
    pub changes: Vec<FileChange>,
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub kind: ChangeKind,
    #[serde(default)]
    pub diff: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ChangeKind {
    Add,
    Delete,
    Update {
        #[serde(default)]
        move_path: Option<String>,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
pub struct McpItem {
    pub id: String,
    #[serde(default)]
    pub server: String,
    #[serde(default)]
    pub tool: String,
    #[serde(default)]
    pub arguments: Value,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub result: Option<McpResult>,
    #[serde(default)]
    pub error: Option<McpError>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpResult {
    #[serde(default)]
    pub content: Vec<Value>,
    #[serde(default)]
    pub structured_content: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub struct McpError {
    #[serde(default)]
    pub message: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtherItem {
    pub id: String,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub arguments: Option<Value>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub success: Option<bool>,
    #[serde(default)]
    pub content_items: Option<Vec<Value>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandApproval {
    pub thread_id: String,
    pub item_id: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub command_actions: Vec<CommandAction>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileApproval {
    pub thread_id: String,
    pub item_id: String,
    #[serde(default)]
    pub grant_root: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionsApproval {
    pub thread_id: String,
    pub item_id: String,
    #[serde(default)]
    pub permissions: Value,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Elicitation {
    pub thread_id: String,
    #[serde(default)]
    pub server_name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInputRequest {
    pub thread_id: String,
    pub questions: Vec<UserInputQuestion>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInputQuestion {
    pub id: String,
    #[serde(default)]
    pub header: String,
    pub question: String,
    #[serde(default)]
    pub is_secret: bool,
    #[serde(default)]
    pub options: Option<Vec<UserInputOption>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInputOption {
    pub label: String,
    #[serde(default)]
    pub description: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_notification_and_command_item_accept_legacy_and_v3_timing_fields() {
        let legacy: ItemNotification = serde_json::from_value(json!({
            "threadId": "thr-1",
            "turnId": "turn-1",
            "item": {"type": "commandExecution", "id": "c1", "command": "ls", "status": "completed"}
        }))
        .unwrap();
        assert_eq!(legacy.timing(), ItemTiming::default());

        let v3: ItemNotification = serde_json::from_value(json!({
            "threadId": "thr-1",
            "turnId": "turn-1",
            "startedAtMs": 1_700_000_000_000_i64,
            "completedAtMs": 1_700_000_001_500_i64,
            "item": {
                "type": "commandExecution",
                "id": "c2",
                "command": "ls",
                "status": "completed",
                "durationMs": null,
                "startedAtMs": 1_700_000_000_100_i64,
                "completedAtMs": 1_700_000_001_600_i64,
            }
        }))
        .unwrap();
        assert_eq!(
            v3.timing(),
            ItemTiming {
                started_at_ms: Some(1_700_000_000_100),
                completed_at_ms: Some(1_700_000_001_600),
            }
        );
        let cmd: CommandItem = serde_json::from_value(v3.item).unwrap();
        assert_eq!(cmd.effective_duration_ms(), Some(1500));

        let envelope_only: ItemNotification = serde_json::from_value(json!({
            "threadId": "thr-1",
            "turnId": "turn-1",
            "completedAtMs": 2500,
            "item": {
                "type": "commandExecution",
                "id": "c3",
                "command": "ls",
                "status": "completed",
                "startedAtMs": null,
                "completedAtMs": null,
            }
        }))
        .unwrap();
        assert_eq!(
            envelope_only.timing().merge(Some(1000), None).elapsed_ms(),
            Some(1500)
        );
    }

    #[test]
    fn mcp_startup_status_accepts_legacy_and_v3_duration_ms() {
        let legacy: McpStartupStatusNotification = serde_json::from_value(json!({
            "name": "optional_broken",
            "status": "failed",
            "error": "handshake failed"
        }))
        .unwrap();
        assert_eq!(legacy.thread_id, None);
        assert_eq!(legacy.name, "optional_broken");
        assert_eq!(legacy.status, "failed");
        assert_eq!(legacy.duration_ms, None);
        assert_eq!(legacy.error.as_deref(), Some("handshake failed"));

        let v3: McpStartupStatusNotification = serde_json::from_value(json!({
            "threadId": "thr-1",
            "name": "docs",
            "environmentId": "local",
            "status": "ready",
            "durationMs": 482,
            "error": null,
            "failureReason": null
        }))
        .unwrap();
        assert_eq!(v3.thread_id.as_deref(), Some("thr-1"));
        assert_eq!(v3.name, "docs");
        assert_eq!(v3.status, "ready");
        assert_eq!(v3.duration_ms, Some(482));
        assert_eq!(v3.error, None);

        let null_duration: McpStartupStatusNotification = serde_json::from_value(json!({
            "threadId": null,
            "name": "docs",
            "status": "starting",
            "durationMs": null
        }))
        .unwrap();
        assert_eq!(null_duration.duration_ms, None);
    }
}
