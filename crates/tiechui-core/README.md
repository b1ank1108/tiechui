# Session execution

`SessionActor::spawn` takes ownership of a writable `SessionStore`, provider
registry, tools, stable system fragments and a `RetryPolicy`. Open or create the
store in `spawn_blocking` before transferring it. Submit protocol `Submission`s
through the returned sender and receive `Event`s through its broadcast receiver.
Clients must handle broadcast lag by rebuilding their view. Dropping all
submission senders or cancelling the supplied shutdown token settles active
work and releases the store's writer lock.

The actor drives provider and scheduler futures itself. Session writes and reloads
move the owned store into `spawn_blocking`; the actor waits for ownership to
return before changing state. Tools receive the current execution scope, working
directory, cancellation token and epoch. Tools must obey their cancellation
contract and settle promptly, including cleaning up any child processes.

原生会话和外部会话通过 `InputQueue` 按消息 ID 编辑、移动和删除待发输入。
移动在同一队列内按相邻消息定位，重放同一次移动不覆盖后来的排序。
原生插话在响应或工具批次结束时接收一条，后续输入在当前回合结束后按序开轮。
暂停期间只投递明确选中的消息。自动出队只取执行配置匹配的队首。
根回合失败且队列非空时自动进入 `turn_failed` 暂停（保留已有的 `user` 暂停）；失败暂停期间空闲提交的新消息直接开轮，原队列保持暂停，重试成功、手动恢复或清空队列时解除暂停并落盘。
中断只影响指定的活动回合，队列保留消息及其附件。

派出会话完成通知经 `SessionHandle.inbox`（仅内存）在首条到达 500 毫秒后合并为一次隐藏通知回合，位于可启动的用户队列消息之后；队列暂停、队首不可发或草稿打开不阻塞通知，且不改变队列状态。`record_started` 将 `runtime.session_started` 写入当前回合（无活动回合时开独立衍生回合），重开与跨运行时回放保持同一条目。

Branch and reload first cancel and settle active
work, then increment the epoch and discard queues from the previous branch.
Submissions and tool updates from old epochs are ignored. `SessionConfig.epoch`
is the first epoch: the TUI's host starts each replacement session (`/new`,
`/resume`, `/reload`) above every epoch its client has seen.

会话换代时，`SessionProjection` 清除上一代的扩展事件。新快照只包含当前会话
恢复的扩展视图，避免切换运行时后沿用原会话的目标或活动状态。

Native model and thinking changes are session entries, restored along the selected
branch. Every assistant message and usage entry records the request's model,
or the returned model when the provider reports server-side fallback, including
when settings change while it streams. Assistant stop reasons and
tool presentation details survive resume; details never enter model requests.
Non-zero usage snapshots are persisted as they arrive and replace earlier
accounting for the same request. Clients receive the last snapshot once when
the request ends, including on interruption or failure. All-zero snapshots
are ignored. Totals include all branches. Resume only restores state; it never
starts a request automatically.

Assistant entries also retain their request's final usage for context estimation;
zero usage explicitly prevents an earlier failed request's snapshot from being
mistaken for that assistant's usage. Older entries use the preceding snapshots.
The actor anchors output fitting on the latest successful non-zero assistant usage
on the selected branch and estimates only trailing messages. Compaction invalidates
earlier anchors; without an anchor, the whole outgoing request is estimated.

Read-only command contributions can request a measured `SessionView`. The actor
retains bounded request-time display observations and usage-prefix fingerprints
in memory, invalidates observations on navigation/model/catalog changes, and
returns structured command panels through the protocol without changing request
or session bytes. Category estimates use the provider's shared estimator.

Background module commands receive an epoch-scoped host for tool-free provider
streams and explicit reference-message appends. These use independent cancellation;
reference messages enter the next request without starting or steering a turn.

Failed/incomplete assistant messages and matching error tool results remain in
the append-only transcript. A `request_omission` custom entry records their entry
IDs. Request context excludes those audit entries, including after resume.
Replay also filters persisted failed/aborted assistants, synthesizes missing tool
results, defers interleaved system messages and drops orphaned results, so a crash
before the audit marker or tool completion remains resumable. Anthropic error
images follow all tool results in their user message.
When a session switches models and the pre-switch active history exceeds 65% of
the target model's automatic compaction trigger (`context_window - reserve_tokens`),
outbound request assembly runs a stateless request-only trim on the prepared
copy: it always protects the last 5 tool rounds, replaces earlier images with
placeholders, and then truncates oversized earlier tool-result bodies (keeping
head/tail previews and omitted byte counts) down to 50% of the trigger.
Thinking-signature prefix-bound targets (providers preserving thinking prefixes,
`claude` model ids, or targets with signed/redacted thinking or opaque replay
signatures in pre-switch active history) skip stateless trimming to keep their
prefix intact. Durable `.jsonl` history and cached projections are never mutated.
Successful tool batches remain in context during retries and are never replayed
by the retry loop. Each model request gets its own bounded retry budget.
Rate-limit, overload and transient-network errors are eligible unless the
provider sets `should_retry == Some(false)`, which stops turn and compaction
summary retries immediately. An ambiguous
request rejection classified by the provider gets one automatic recovery after
two seconds within the same request budget; repeating it stops recovery.
Exponential backoff caps at `max_delay` (default 60 s), while server-directed
`retry_after` delays are accepted up to `max(max_delay, 120 s)` (still bounded
by `max_turn_duration_sec`); a server delay above that cap ends retries
immediately. While thinking is buffered before any visible text or tool call and
within the buffer cap, a retryable `TransientNetwork` stream drop discards the
buffered thinking silently without emitting or auditing partial blocks before
retrying on the normal retry budget; exhausted retries, non-retryable drops,
visible output, or buffer-cap overflow flush and audit partial output as before.
Context overflow compacts and retries once when automatic
compaction is enabled; a second overflow ends recovery.
Quota/billing exhaustion is terminal. `[retry]` config defaults to `enabled = true`,
`max_retries = 3`, `base_delay_ms = 2000`, and `max_delay_ms = 60000`; a supplied
table replaces the earlier layer's table, with omitted fields using defaults.
Delays must be positive and the maximum must be at least the base delay.
Each scheduled wait and subsequent attempt emits `request_retry`; turn completion
ends retry activity. The TUI enters waiting status titled `Retrying request` with
Esc and pauses the activity timer until the retry starts, just as for prompts.
`chui exec` reports one-line retry messages on stderr and events in `--json`.

`Op::Retry` (the TUI's argument-free `/retry`) runs one manual recovery attempt,
or starts the scheduled attempt immediately during backoff. It adds no input and
does not re-execute settled tools. Interactions and non-empty queues block recovery
except when the queue is paused for `turn_failed`, in which case a successful retry
lifts that pause; new input cancels a pending wait. Model/thinking changes keep the wait active and
apply to its next attempt. A branch-local `request_recovery` entry preserves
the failed request's system/input context and diagnostic, including empty failures,
so resume offers manual recovery without restarting timers or input hooks.
Subsequent messages or compaction invalidate that point. `RetryAvailable` reports
the manual entry point; the TUI shows its countdown separately from the working
status and clears the failure hint on input.

Native compaction belongs to the actor. `/compact [instructions]` settles active
work first; automatic checks run at response boundaries and before the next
request. `[compaction]` defaults to `enabled = true`, `reserve_tokens = 16384`,
and `keep_recent_tokens = 20000`. Token settings are non-negative safe integers,
including zero; a supplied table replaces the earlier layer. The strict threshold
is context tokens greater than the model window minus the reserve. Preparation
uses the session projection and the existing usage anchor/shared estimator,
including its image allowance, and keeps complete tool call/result groups.
`[compaction.model_overrides."provider/model"]` can override either token setting
for a model; omitted settings inherit the ordinary values.

Summary requests use the current model and reasoning level, the provider stream
and retry policy, separate initial, update and split-turn prompts, and no tools
or explicit cache writes. Read/modified file lists survive successive
checkpoints. Truncated or tool-calling summaries are rejected. Only a complete result appends the existing
`Compaction` entry; failed or cancelled summaries leave the transcript unchanged.
Overflow and recoverable truncated responses omit the failed attempt before one
compact-and-retry recovery. Queued input survives compaction and cancellation;
goal continuations wait until the actor is idle. Compaction resets request display
observations, recovery, cache-prefix attribution and earlier usage anchors.

A summary request estimated above the window minus its output room, or rejected
as a context overflow, omits the oldest whole rounds of its input copy after the
opening request, keeping the last round; at most two reductions per operation,
sharing the retry budget. Such a checkpoint records `degraded` and the omitted
entry range, says so in its summary and renders as degraded. Three consecutive
automatic failures, or a checkpoint that leaves the context above the threshold,
pause automatic compaction until a new model-visible entry or `/compact`. Without a
usage anchor (a new session, the first request after a checkpoint, or a provider
that reports no usage) the threshold estimate covers the whole next request,
including the system prompt and visible tools. When those alone exceed the
threshold no checkpoint can help, so only overflow recovery and `/compact` run.

Ordered `Compactor` contributors can cancel or supply a checkpoint, once per
operation, and restore context it loses. Restored items are budgeted against the
remaining headroom, deduplicated by key, stored in the entry's `details.restored`
and replayed after the summary. Hooks register their existing `PreCompact` callback
through this contribution. Protocol start/progress/end events expose the
prepare, summarize, restore and commit phases, retry and reduction counts, and
failure; summary items render live and after resume. Summary usage contributes to
session totals without becoming a context anchor. Tree-navigation branch
summarization is outside this implementation.

Tool input schemas are validated before scheduling with `jsonschema`; `schemars`
generates schemas but does not validate model-generated arguments. Default features are disabled so schema
validation cannot fetch remote references. Required-property and type errors use
fixed wording (`must have required properties <name>`, `must be <type>`); other
schema constraints retain the validator's detailed diagnosis inside the same
`Validation failed for tool` error result. Optional non-nullable null properties
are removed recursively before primitive coercion and validation; required nulls
remain subject to validation. Tools receive the converted arguments, while error
messages and the persisted call retain the original arguments.
The transitive `borrow-or-share` 0.2.4 dependency uses MIT No Attribution;
`deny.toml` permits MIT-0 only for that crate and version after reviewing its
bundled license text.

`tests/fixtures/tool-errors.json` holds the expected validation, coercion,
missing-tool, truncated-call and failure texts. Replay closes a dangling call
with `No result provided`. Cancellation uses `Operation aborted`; execution
failures preserve the tool's error message.

原生回合循环内置轻量提醒版跨轮工具失控检测：按工具步追踪连续重复失败家族（含穿透 `run_code` 的 `ProgramRun` 结构化子调用失败记录）与无进展状态轮询（`shell_output`/`shell_list`/`subagent_result`/`subagent_list` 及 `run_code` 内的 `TASK_POLLING_NO_PROGRESS`），连续达到 3 轮时在下一轮出站请求的临时尾部（`temporary_tail`）注入一次性换思路提醒并重置计数，不硬停回合、不改写既有提示词缓存前缀、不落盘写入会话 `.jsonl`；`grep`/`find` 及 `bash`/`sh`/`zsh`/`shell` 运行简单 `rg`/`grep`/`git grep`/`find`/`fd` 的预期无匹配退出，以及产生实际进展的非轮询调用或游标推进均不误触发。
