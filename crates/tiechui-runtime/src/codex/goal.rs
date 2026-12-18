use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tiechui_protocol::CommandInfo;
use tokio::sync::{mpsc, oneshot};

use super::CodexBackend;
use crate::backend::{BackendEvent, CommandAction};
use crate::rpc::{CallError, RpcError};

pub(super) const VIEW: &str = "tiechui.goal.view";

#[derive(Deserialize, Serialize)]
#[serde(rename_all(deserialize = "camelCase", serialize = "snake_case"))]
enum Status {
    Active,
    Paused,
    Blocked,
    UsageLimited,
    BudgetLimited,
    Complete,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Goal {
    pub thread_id: String,
    objective: String,
    status: Status,
    token_budget: Option<u64>,
    tokens_used: u64,
    time_used_seconds: u64,
}

impl Goal {
    pub fn view(&self) -> Value {
        let mut data = json!({
            "objective":self.objective, "status":self.status, "deferred":false,
            "tokens_used":self.tokens_used, "usage_complete":true,
            "time_used_seconds":self.time_used_seconds,
        });
        if let Some(budget) = self.token_budget {
            data["token_budget"] = budget.into();
        }
        data
    }
}

#[derive(Default)]
pub(super) struct Pending(Mutex<Option<Request>>);

impl Pending {
    pub fn take(&self, id: i64) -> Option<Request> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_if(|r| r.id == id)
    }

    pub fn close(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

pub(super) struct Request {
    id: i64,
    method: &'static str,
    thread: String,
    reply: oneshot::Sender<Result<String, String>>,
}

impl Request {
    fn read(&self, response: Result<Value, RpcError>) -> Result<Option<Goal>, String> {
        let method = self.method;
        let mut response = response.map_err(|e| CallError::Rpc(e).describe("codex", method))?;
        match method {
            "thread/goal/clear" if response["cleared"] == true => return Ok(None),
            "thread/goal/clear" => {
                return Err("codex thread/goal/clear: goal was not cleared".into());
            }
            "thread/goal/get" if response.get("goal") == Some(&Value::Null) => return Ok(None),
            _ => {}
        }
        let value = response
            .get_mut("goal")
            .ok_or_else(|| format!("codex {method}: missing goal"))?;
        let goal: Goal = serde_json::from_value(value.take())
            .map_err(|error| format!("codex {method} response: {error}"))?;
        if goal.thread_id != self.thread {
            return Err(format!("codex {method}: goal belongs to another thread"));
        }
        Ok(Some(goal))
    }

    pub async fn finish(
        self,
        response: Result<Value, RpcError>,
        out: &mut crate::process::Outbox,
    ) -> bool {
        let goal = match self.read(response) {
            Ok(goal) => goal,
            Err(error) => {
                let _ = self.reply.send(Err(error));
                return true;
            }
        };
        let data = goal.as_ref().map_or(Value::Null, Goal::view);
        let text = match goal {
            Some(goal) => format!(
                "Goal\nStatus: {}\nObjective: {}",
                data["status"].as_str().unwrap_or_default(),
                goal.objective
            ),
            None => "No goal set.".into(),
        };
        let sent = out
            .emit_after_flush(BackendEvent::Extension { name: VIEW, data })
            .await;
        let _ = self.reply.send(Ok(text));
        sent
    }
}

impl CodexBackend {
    pub(super) async fn refresh_commands(&mut self, events: &mpsc::Sender<BackendEvent>) {
        let mut commands = self.skills.clone();
        let result = self.goal_command("").await;
        self.goals_available = result.is_ok();
        match result {
            Ok(_) => {
                commands.retain(|command| command.name != "goal");
                commands.push(CommandInfo {
                    name: "goal".into(),
                    description: "Set or inspect the Codex thread goal".into(),
                    argument_hint: Some("[objective | pause | resume | clear]".into()),
                    kind: Default::default(),
                });
            }
            Err(error) => super::debug(&error),
        }
        let _ = events.send(BackendEvent::Commands(commands)).await;
    }

    pub(super) async fn goal_command(&self, args: &str) -> Result<CommandAction, String> {
        let thread = self.thread_id()?;
        let (method, params) = match args.trim() {
            "" => ("thread/goal/get", json!({"threadId":thread})),
            "clear" => (
                "thread/goal/clear",
                json!({"threadId":thread,"origin":"user"}),
            ),
            cmd => {
                let mut params = json!({"threadId":thread,"origin":"user",
                    "status":if cmd == "pause" { "paused" } else { "active" }});
                if !matches!(cmd, "pause" | "resume") {
                    params["objective"] = cmd.into();
                }
                ("thread/goal/set", params)
            }
        };
        let run = self.running()?;
        let id = run.rpc.next_id();
        let (reply, received) = oneshot::channel();
        *run.shared.goal.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(Request {
            id,
            method,
            thread,
            reply,
        });
        let result = async {
            run.rpc.write_request(id, method, params).await?;
            tokio::time::timeout(self.timeouts.request, received)
                .await
                .map_err(|_| CallError::Timeout.describe("codex", method))?
                .map_err(|_| format!("codex exited before it answered {method}"))?
                .map(CommandAction::Output)
        }
        .await;
        run.shared.goal.take(id);
        result
    }
}
