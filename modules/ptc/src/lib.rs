//! JavaScript orchestration through the host's tool invocation path.

mod engine;
mod heap;
mod output;
mod signatures;
mod store;

pub use output::TASK_POLLING_NO_PROGRESS_CODE;
pub use store::{
    DoctorLockGuard, DoctorStateLock, PreparedSessionStoreCleanup, prepare_session_store_cleanup,
    remove_session_store, remove_session_store_for_home, try_lock_existing_state_for_doctor,
    validate_session_id, validate_store_file,
};

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tiechui_module_api::{
    CancellationToken, Compactor, Concurrency, Module, ModuleConfig, Registry, RestoreContext,
    RestoredContext, Tool, ToolContext, ToolError, ToolOutput, async_trait,
    futures::{StreamExt, future::BoxFuture, stream::FuturesUnordered},
    model::{ToolCall, ToolSpec},
    protocol::{ProgramCall, ProgramCallState, ProgramRun},
    serde_json::{self, Value, json},
    tools::ToolUpdate,
};
use tokio::sync::{Semaphore, mpsc};

const DESCRIPTION: &str = include_str!("description.txt");
const SOURCE: &str = "ptc";
const RESTORE_KEY: &str = "session_store";
const JS_BUDGET: Duration = Duration::from_secs(30);
const MAX_CALLS: usize = 200;
const MAX_RESULT: usize = 1024 * 1024;

#[derive(Clone, Default)]
pub struct PtcModule {
    store_root: Option<PathBuf>,
}

impl PtcModule {
    pub fn for_home(home: &Path) -> Self {
        Self {
            store_root: Some(home.join("state").join("ptc")),
        }
    }
}

impl Module for PtcModule {
    fn id(&self) -> &str {
        "ptc"
    }
    fn register(&self, registry: &mut Registry, _: &ModuleConfig) -> Result<(), ToolError> {
        registry.register_tool_transform(Arc::new(signatures::SignaturesTransform));
        registry.register_compactor(Arc::new(self.clone()));
        registry.register_tool(Arc::new(RunCode {
            spec: ToolSpec {
                name: "run_code".into(),
                description: DESCRIPTION.trim_end().into(),
                input_schema: json!({
                    "type":"object", "properties": {
                        "code":{"type":"string", "maxLength":65536, "description":"Async JavaScript function body, at most 64 KiB UTF-8."},
                        "description":{"type":"string", "description":"One sentence describing the program."},
                        "timeout":{"type":"number", "minimum":1, "maximum":3600, "description":"Optional wall-clock limit in seconds."}
                    }, "required":["code"], "additionalProperties":false
                }),
            },
            budget: JS_BUDGET,
            store_root: self.store_root.clone(),
        }))
    }
}

#[async_trait]
impl Compactor for PtcModule {
    async fn restore(
        &self,
        context: &RestoreContext,
        cancel: CancellationToken,
    ) -> Result<Vec<RestoredContext>, ToolError> {
        if cancel.is_cancelled() {
            return Err(ToolError("Operation aborted".into()));
        }
        let limit = context.item_tokens.min(context.total_tokens);
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(summary) = read_store_summary(self.store_root.clone(), context, &cancel).await?
        else {
            return Ok(Vec::new());
        };
        let Some(text) = fit_store_summary(&summary, limit, context.estimate) else {
            return Ok(Vec::new());
        };
        let version = format!("sha256:{:x}", Sha256::digest(text.as_bytes()));
        Ok(vec![RestoredContext {
            source: SOURCE.into(),
            key: RESTORE_KEY.into(),
            version,
            text,
        }])
    }
}

async fn read_store_summary(
    store_root: Option<PathBuf>,
    context: &RestoreContext,
    cancel: &CancellationToken,
) -> Result<Option<store::StoreSummary>, ToolError> {
    let session_store = store::SessionStore::new(
        store_root,
        context.lifecycle.session_id.clone(),
        context.lifecycle.transcript_path.clone(),
    );
    let wait = store::StoreWait {
        cancel: cancel.clone(),
        deadline: None,
    };
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ToolError("Operation aborted".into())),
        result = tokio::task::spawn_blocking(move || session_store.summary(&wait)) => result,
    };
    unwrap_restore_read(result, cancel)
}

fn unwrap_restore_read(
    result: Result<Result<Option<store::StoreSummary>, ToolError>, tokio::task::JoinError>,
    cancel: &CancellationToken,
) -> Result<Option<store::StoreSummary>, ToolError> {
    match result {
        Ok(Ok(summary)) => Ok(summary),
        Ok(Err(_)) if cancel.is_cancelled() => Err(ToolError("Operation aborted".into())),
        Ok(Err(_)) => Ok(None),
        Err(err) => Err(ToolError(format!("PTC store restore failed: {err}"))),
    }
}

fn fit_store_summary(
    summary: &store::StoreSummary,
    limit: u64,
    estimate: fn(&str) -> u64,
) -> Option<String> {
    let full = render_store_summary(summary, summary.entries.len());
    if estimate(&full) <= limit {
        return Some(full);
    }
    if estimate(&render_store_summary(summary, 0)) > limit {
        return None;
    }
    let (mut low, mut high) = (0, summary.entries.len() - 1);
    while low < high {
        let mid = (low + high).div_ceil(2);
        if estimate(&render_store_summary(summary, mid)) <= limit {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    Some(render_store_summary(summary, low))
}

fn render_store_summary(summary: &store::StoreSummary, shown: usize) -> String {
    let total = summary.entries.len();
    let noun = if total == 1 { "entry" } else { "entries" };
    let total_size = format_bytes(summary.total_bytes);
    let mut out = format!(
        "<ptc_session_store entries=\"{total}\" total_bytes=\"{}\">\n\
         Stored values available in `run_code` via `load(key)` / `storeKeys()` ({total} {noun}, {total_size} total; values omitted):",
        summary.total_bytes
    );
    for entry in summary.entries.iter().take(shown) {
        let key = format_store_key(&entry.key);
        out.push_str(&format!(
            "\n- {key}: {}, {}",
            entry.value_type,
            format_bytes(entry.bytes as u64)
        ));
    }
    let omitted = total - shown;
    if omitted > 0 {
        let more = if shown > 0 { " more" } else { "" };
        let key_noun = if omitted == 1 { "key" } else { "keys" };
        out.push_str(&format!(
            "\n[{omitted}{more} {key_noun} omitted; call storeKeys() inside run_code to list all.]"
        ));
    }
    out.push_str("\n</ptc_session_store>");
    out
}

fn format_store_key(key: &str) -> String {
    serde_json::to_string(key)
        .unwrap_or_else(|_| format!("\"{key}\""))
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
}

fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        format_scaled(bytes, MIB, "MiB")
    } else if bytes >= KIB {
        format_scaled(bytes, KIB, "KiB")
    } else {
        format!("{bytes} B")
    }
}

fn format_scaled(bytes: u64, unit: u64, suffix: &str) -> String {
    if bytes >= unit * 10 {
        let whole = (bytes + unit / 2) / unit;
        return format!("{whole} {suffix}");
    }
    let tenths = (bytes.saturating_mul(10) + unit / 2) / unit;
    let whole = tenths / 10;
    let frac = tenths % 10;
    if frac == 0 {
        format!("{whole} {suffix}")
    } else {
        format!("{whole}.{frac} {suffix}")
    }
}

struct RunCode {
    spec: ToolSpec,
    budget: Duration,
    store_root: Option<PathBuf>,
}

enum Event {
    Call {
        index: usize,
        name: String,
        arguments: Value,
        error: Option<String>,
    },
    Finished(engine::Result),
}

struct Reply {
    index: usize,
    name: String,
    payload: String,
    error: bool,
    structured: bool,
}

impl Reply {
    fn from_result(index: usize, name: String, result: Result<(String, bool), String>) -> Self {
        let (error, payload, structured) = match result {
            Ok((payload, structured)) => (false, payload, structured),
            Err(message) => (true, message, false),
        };
        Self {
            index,
            name,
            payload,
            error,
            structured,
        }
    }
}

struct ChildOutcome {
    index: usize,
    state: ProgramCallState,
    reply: Reply,
    poll: Option<output::ShellOutputPoll>,
}

#[async_trait]
impl Tool for RunCode {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    fn concurrency(&self, _: &Value) -> Concurrency {
        Concurrency::Delegated
    }
    async fn run(&self, call: ToolCall, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let code = call.arguments["code"]
            .as_str()
            .filter(|code| code.len() <= 64 * 1024)
            .ok_or_else(|| ToolError("code must be a string of at most 64 KiB UTF-8".into()))?
            .to_owned();
        let timeout = call
            .arguments
            .get("timeout")
            .map(|value| {
                value
                    .as_f64()
                    .filter(|s| s.is_finite() && (1.0..=3600.0).contains(s))
                    .map(Duration::from_secs_f64)
                    .ok_or_else(|| ToolError("timeout must be between 1 and 3600 seconds".into()))
            })
            .transpose()?;
        let invoker = ctx
            .invoker
            .clone()
            .ok_or_else(|| ToolError("Tool invocation is unavailable.".into()))?;
        let cancel = ctx.cancel.child_token();
        let _guard = cancel.clone().drop_guard();
        let deadline = timeout.map(|duration| Instant::now() + duration);
        let (events, mut inbox) = mpsc::unbounded_channel();
        let (replies, responses) = std::sync::mpsc::channel();
        let engine_cancel = cancel.clone();
        let budget = self.budget;
        let session_store = store::SessionStore::new(
            self.store_root.clone(),
            ctx.scope.thread_id.0.clone(),
            invoker.session_path(),
        );
        let thread = std::thread::Builder::new()
            .name("run_code".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    engine::run(
                        code,
                        session_store,
                        events.clone(),
                        responses,
                        engine_cancel,
                        deadline,
                        budget,
                    )
                }))
                .unwrap_or_else(|_| engine::Result::error("JavaScript engine panicked"));
                let _ = events.send(Event::Finished(result));
            })?;
        let permits = Arc::new(Semaphore::new(4));
        let mut children: FuturesUnordered<BoxFuture<'static, ChildOutcome>> =
            FuturesUnordered::new();
        let mut poll_guard = output::ShellOutputPollGuard::default();
        let mut record = ProgramRun::default();
        let mut finished = None;
        let mut abandoned = 0;
        let mut dirty = false;
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        let deadline_wait = async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(deadline_wait);
        loop {
            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled(), if !cancel.is_cancelled() => cancel.cancel(),
                _ = &mut deadline_wait, if !cancel.is_cancelled() => cancel.cancel(),
                Some(mut outcome) = children.next(), if !children.is_empty() => {
                    poll_guard.apply(&mut outcome.state, &mut outcome.reply, outcome.poll);
                    let child: &mut ProgramCall = &mut record.calls[outcome.index - 1];
                    child.state = outcome.state;
                    child.error = outcome.reply.error.then(|| outcome.reply.payload.clone());
                    let _ = replies.send(outcome.reply);
                    dirty = true;
                }
                event = inbox.recv(), if finished.is_none() => {
                    match event {
                        Some(Event::Call { index, name, arguments, error }) => {
                            record.calls.push(ProgramCall {
                                id: format!("{}.{index}", call.id), name: name.clone(),
                                arguments: output::arguments(arguments.clone()),
                                state: ProgramCallState::Running, error: None,
                            });
                            let mut child_ctx = ctx.clone();
                            child_ctx.cancel = cancel.child_token();
                            // Child output stays inside the program; progress is the call's state.
                            child_ctx.updates = Arc::new(|_| {});
                            let child = ToolCall {
                                id: format!("{}.{index}", call.id), name, arguments, opaque: None,
                            };
                            children.push(Box::pin(invoke(index, child, child_ctx, invoker.clone(), permits.clone(), error)));
                            dirty = true;
                        }
                        Some(Event::Finished(result)) => {
                            abandoned = record.calls.iter().filter(|call| call.state == ProgramCallState::Running).count();
                            finished = Some(result);
                            cancel.cancel();
                        }
                        None => {
                            finished = Some(engine::Result::error("JavaScript thread disconnected"));
                            cancel.cancel();
                        }
                    }
                }
                _ = tick.tick() => {
                    if dirty {
                        (ctx.updates)(ToolUpdate {
                            call_id: call.id.clone(), epoch: ctx.epoch,
                            output: ToolOutput { details: Some(json!(record)), ..Default::default() },
                        });
                        dirty = false;
                    }
                }
            }
            if finished.is_some() && children.is_empty() {
                break;
            }
        }
        thread
            .join()
            .map_err(|_| ToolError("JavaScript thread panicked".into()))?;
        output::finish(
            finished.ok_or_else(|| ToolError("Missing program result".into()))?,
            record,
            abandoned,
        )
    }
}

async fn invoke(
    index: usize,
    call: ToolCall,
    ctx: ToolContext,
    invoker: Arc<dyn tiechui_module_api::ToolInvoker>,
    permits: Arc<Semaphore>,
    error: Option<String>,
) -> ChildOutcome {
    let mut poll = None;
    let result = async {
        if let Some(error) = error {
            return Err(error);
        }
        let _permit = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err("Operation aborted".into()),
            permit = permits.acquire() => permit.map_err(|_| "Tool queue closed".to_owned())?,
        };
        let tool = invoker
            .get(&call.name)
            .ok_or_else(|| format!("Unknown or unavailable tool {}", call.name))?;
        if !tool.programmatic() {
            return Err(format!("{} cannot be called from run_code", call.name));
        }
        let is_mcp = signatures::is_mcp_server_tool(tool.as_ref());
        let output = invoker.invoke(call.clone(), ctx.clone()).await;
        poll = output::ShellOutputPoll::extract(&call.name, &output, is_mcp);
        output::resolve_reply(&call.name, &output, is_mcp)
    }
    .await;
    let state = match &result {
        Ok(_) => ProgramCallState::Completed,
        Err(_) if ctx.cancel.is_cancelled() => ProgramCallState::Cancelled,
        Err(_) => ProgramCallState::Failed,
    };
    ChildOutcome {
        index,
        state,
        reply: Reply::from_result(index, call.name, result),
        poll,
    }
}

#[cfg(test)]
mod tests;
