# 外部 Agent Runtime

驱动通过 `Started` 返回当前模型和线程选项，通过 `BackendEvent::Models` 发布模型
目录，通过 `BackendEvent::Retry`、`CompactionStarted` / `CompactionEnded`、
`Limits`（经 `SessionConfig.limits_hook` 回调）与 `TurnCompleted.failure` 上报重试、
压缩、额度窗口与结构化失败类别，并通过无副作用的 `Driver::list_models` 在打开会话前返回 `ModelCatalogue`
（含 `models` 与可选 `default_model`）：`codex` 经 `model/list`、`claude` 经
`--no-session-persistence --strict-mcp-config` 下的 `initialize`（保持最低版本
`2.1.322` 门禁）、`agy` 经 `agy models`、`fake` 返回固定目录，均不落盘会话或
rollout 文件；并通过可选的 `Driver::read_limits` 按需查询套餐额度窗口（不支持主动
查询的驱动默认返回 `Ok(None)`，`codex` 复用临时 `codex app-server` 探活查询
`account/rateLimits/read`，未登录时的 `-32600` 返回空列表）。执行模式和速度沿用运行时原始值。会话在调用 `Backend::set_runtime_options`
前校验整次提交，在活动分支用 `runtime.options` 记录显式偏好。

重开时只恢复当前 runtime 的选择。某个值不再可用时优先采用线程报告的可用值，
其次用模型默认值。切换模型时保留显式偏好，以便切回原模型后恢复。

`runtime.turn_end` 的可选字段 `native_turn` 保存外部线程 ID 和该轮的原生标识，可选字段 `failure` 保存失败回合的结构化失败类别（`usage_limit`、`rate_limit`、`billing`、`login_required`）及可选窗口、恢复时间或登录命令。
Codex 记录根线程的 turn ID，Claude Code 记录本轮最后一条根助手消息的 `uuid`。
`native_turn_for` 按本地回合 ID 查询活动分支，旧记录没有标识时返回 `None`。
`SessionHistory` 让持有外部线程的会话处理分叉和回滚。原生回合标识只在所属
线程内有效。驱动支持复制整个线程时，可以在末轮没有回合标识的情况下分叉。
`Backend::fork_thread` 和 `Backend::revert_thread` 默认返回 `NativeOutcome::Handoff`。
会话在新线程上用 `full_thread_summary` 交接保留分支的全部回合，只在第一条
输入前附上交接文本。原生调用失败时直接返回错误，会话保持不变。

Claude Code 原生回退后，重开会话时从活动分支的 `session.branch` 找到最后保留的
根回合，用同一线程的助手消息 UUID 续接。新根回合成功结束后恢复普通续接。
中断、失败和衍生回合都保留回退位置。

排队消息保存入队时的模型和生效选项。立即发送只向设置匹配且支持插话的活动
回合投递，不能接收时保留原消息。驱动先报告回合结束时，会话等异步插话
回执到达再结算，接受的输入归入原回合，拒绝的输入保留原 ID 和位置。
根回合以 `failed` 结束且仍有待发消息时，会话自动以 `turn_failed` 暂停队列，
用户主动暂停则保持 `user`；失败暂停期间空闲提交的新消息直接开轮，原队列
保持停住，直到恢复或队列清空时解除。`claude` 与 `codex` 声明 `retry` 能力并接受
`Op::Retry`：当活动分支末轮为带用户消息的失败根回合且之后无 `runtime.switch` 时，
会话通过 `RetryAvailable(true)` 告知可重试（开新轮或衍生轮时发出 `false`，重开和
回退按同一规则重算）；`Op::Retry` 按当前模型与选项直接把该轮最后一条用户记录
（含已读插话和图片）原样再开一轮，不入队，重试轮正常完成后解除 `turn_failed`
暂停并继续出队。追加会话条目因磁盘已满或超出配额失败时，会话先发出数据为 `null`
的扩展事件 `tiechui.disk_full`，再照旧上报错误并关闭。
派出会话完成通知经 `SessionHandle.inbox` 在首条后 500 毫秒合并为根回合提交，等待快照、审批和未确认插话完成，队列暂停与草稿不阻塞送达；`record_started` 将 `runtime.session_started` 写入当前回合或独立衍生回合。

Codex 每次 `turn/start` 用 `effort` 和 `serviceTier` 发送当前模型支持的选择。
请求被拒或根线程的 `thread/settings/updated` 回报不同的值时，会话按本轮输入的
`submission_id` 发出 `Error` 和更正后的 `SessionUpdated`，回合记为失败。
恢复上次接受的选项时，保留发送后用户另选的值。

Codex 线程能响应 `thread/goal/get` 时，`goal` 命令可查询、设置、暂停、恢复和清除目标。
命令回执和根线程通知按收帧顺序更新 `tiechui.goal.view`。原生目标由 chui 独立恢复。
根回合的 `tiechui.runtime.activity` 区分运行、等待与空闲。等待 `sleep`、审批或回答时，
仍可向该回合发送引导和中断，Codex 自行开始的根回合也遵循这条规则。

Claude 在握手结束后通过控制请求应用选项。插话帧携带顶层 `uuid`，等 `command_lifecycle`
报告 `started`（或 `completed`）才确认接收，`cancelled` 按撤回合并进单个 `InputRetracted`
回到草稿；停止前对每条未读插话发 `cancel_async_message`，有未读插话时不因前轮错误收割进程，
进程退出或关闭会话时按是否已中断分别撤回或退回待发队列。模型声明 `supportsEffort` 和 `xhigh`，
会话的 `get_settings` 也确认可用时，目录才提供 `ultracode`。驱动用 `xhigh` 和
`ultracode` 开关设置模式，离开时显式关闭。会话按 `applied` 的回执更新选中值，
包括重启后还原的结果。内置 MCP 配置原子写入 `$TIECHUI_HOME/run/` 下的 `0600`
临时文件并经 `--mcp-config <路径>` 传入，不在命令行参数中携带令牌，并在进程退出
或丢弃时清理。`SessionConfig.project_trust` 将目录信任决定（默认 `Undecided`）
传入 `StartParams.project_trust`；Claude 会话在启动、重载与分支回放时发布
`tiechui.claude.project_settings`（停用时列出来源、类别与截断后的命令或环境变量名，
已加载时为 `null`），并在内部重启上报变化时同步更新。agy 的执行档位由模型 ID 表达。

Codex、Claude 和 ACP 对同一待答请求只登记一次。agy 的子代理结果可以在根回合
结束后到达，结果与状态跟随原始调用 ID，客户端按 `agent_id` 取最新状态。
外部 runtime（`codex`、`claude`、`agy` 与测试替身）的命令展示、审批卡片与落盘会话
JSONL 统一脱敏常见密钥（GitHub PAT、Bearer、`sk-*`、AWS `AKIA`/`ASIA` 及常见密钥赋值），
不改写实际交给子进程执行的原始命令，也不放宽会话级审批安全检查。
