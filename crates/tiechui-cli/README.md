# tiechui-cli

The `chui` and `tiechui` command-line entry points share a current-thread Tokio
runtime. See the [root README](../../README.md) for configuration and usage.

## 打开会话

`chui app-server` 只通过 `session/open` 新建聊天。传入
`{"cwd":"/project","inline_visuals":true}` 可为新会话开启内嵌可视化，省略开关时默认关闭。
用 `path` 重开时，服务端沿用会话创建时的选择，忽略请求中的 `inline_visuals`。

`session/close` 接受可选 `keep_running`。传入 `{"thread_id":"...","keep_running":true}`
且会话仍有运行中回合、待决审批/提问、待发队列或活跃子代理时，服务端仅移除当前客户端
持有与输入阻塞，会话留在后台继续落盘并向在线客户端广播 `session/event`；当最后一个
持有者在已有 `close_pending` 状态下断连且会话仍忙时同样推迟关闭。一旦会话回到空闲
且仍无持有者，服务端自动释放会话并广播 `session/closed` 与 `sessions/changed`；期间
再次调用 `session/open` 会直接重新附着到当前活会话。

关闭会使同一客户端更早发出、尚未完成的打开与重载失效，这些请求返回 `session ended`。
重载或切换 Runtime 失败而导致会话结束时，所有打开该会话的客户端各收到一次带 `error`
的 `session/closed`。没有打开该会话的客户端也可以切换 Runtime，但不会因此成为持有者。

## GitHub

`chui app-server` 在执行主机上调用 `PATH` 中的 `gh`。`git/pr` 返回当前分支
的 PR 状态。`git/pr_details` 接受 `root`、`repo`（`owner/repo`）和 `number`，
按编号读取详情。缺失的统计和查询错误以不同的状态返回，客户端不接收
`gh` 的错误原文。协议类型见 [app-server.ts](../../schema/app-server.ts)。

在会话中，成功的 `gh pr create` 输出和 `git push` 的分支更新记录分别产生
`tiechui.github.pull_request` 的 `created` 和 `pushed` 活动。推送只关联已核对
分支和提交的既有 PR。服务将活动随 `session/event` 发给客户端，重开时按原
工具调用恢复，不把它们发给模型。

服务只查询这些 PR 对应提交的 GitHub Actions 运行。已完成的运行通过
`tiechui.github.ci_result` 报告通过、失败或取消。每个运行的每次尝试只
记录一次。重开会话时恢复原提交和结果，补查断开期间的重跑。

## 外部会话选项

`runtimes/list` 和会话快照中的 `branch`、`fork`、`rewind` 分别控制编辑重发、
分叉和回退入口。Codex、Claude Code 和 agy 均声明这三项能力。外部会话只在
空闲时接受这些操作。分叉保留目标轮，编辑重发和回退只保留目标轮之前的对话。
外部会话分叉失败时，服务删除本次新建的分叉文件，保留源会话并返回错误。
无法原生处理时，服务在同一运行时新开线程并交接保留的对话。回退文件时沿用
`turn/rewind_check` 返回的模式。

`chui app-server` 在 `runtimes/list` 中用 `capabilities.runtime_options` 标明驱动
是否支持调整执行选项，并提供 `runtimes/models { runtime, refresh? }` 在打开会话前
预拉模型目录与各模型的 `runtime_options`（外部驱动结果在守护进程内缓存并做并发单飞
去重，`refresh: true` 强制刷新，失败不缓存，且不创建任何会话文件；原生 `chui`
实时读取 `providers.toml`）。打开会话后也可从当前模型的 `runtime_options` 读取可选值。
例如用 `session/submit` 提交 `{"kind":"set_runtime_options","options":{"effort":"high"}}`
只更新执行模式。等 `session_updated` 确认当前值，拒绝原因由 `error` 返回。
`Op::SwitchRuntime` 同步接受可选 `model`、`thinking`（仅原生）与 `runtime_options`
（仅支持该能力的外部驱动），切换前按目标能力位校验，切换完成后的快照与首轮请求直接
生效目标配置。Bot 的外部默认值同样使用 `runtime_options`，跨会话派发（`session_start` /
`session_switch_runtime`）同样通过 `runtime_options` 传参。原生会话使用 `thinking` 与 `set_thinking`。

`runtimes/limits { runtime, refresh? }` 返回本机指定 runtime 在内存中保存的最新套餐额度
窗口（未知 runtime 拒绝，尚无上报时返回空列表且省略 `updated_at`）。外部会话上报额度
窗口时按窗口 id 合并（同 id 替换，其余窗口保留至其 `resets_at` 过期后移除）；传入
`refresh: true` 且该驱动支持主动查询（如 Codex 通过临时 `codex app-server` 调用
`account/rateLimits/read`）时，服务即时查询并整体替换已存窗口（不做缓存和并发合并，
查询失败返回错误并保留旧值，不支持查询的 runtime 返回已存窗口）。合并或替换导致窗口
变化时向所有已连接客户端广播 `runtimes/limits_changed` 通知，内容不变时仅刷新
`updated_at` 而不重复广播。

启动外部会话与子代理时（新建、重开、重载、切换 Runtime、分叉、Bot 派发、内置 MCP
子代理与原生会话派出的外部子代理，`yolo` 模式不例外），服务从共享的 `TrustStore`
查询工作目录的信任决定（受管工作树继承所属项目根的决定）并传入 `SessionConfig.project_trust`。
Claude Code 会话未信任且存在自动执行项目设置时停用项目级与本地级设置并发布
`tiechui.claude.project_settings`，已加载时该事件数据为 `null`；调用 `trust` 与
`session/reload` 后按新信任状态重启并续接原对话。

## 会话输入队列

`session/submit` 通过 `move_queued`、`edit_queued`、`delete_queued` 和
`send_queued_now` 操作 `message_id`，通过 `set_queue_paused` 设置自动出队。
移动还要给出 `anchor_id`、`position` 和每次操作独有的 `operation_id`。
服务端确认队列操作后，可从 `session/snapshot` 读取更新后的 `queue_updated`。
收到 `-32012` 时按 `data.kind` 处理冲突，目标或锚点离队时刷新队列。

## 会话计划

内置工具 `set_plan` 以独占并发（`Concurrency::Exclusive`）执行，使同一回合内批量
发出的计划更新按调用顺序依次写入 `tiechui.plan` 条目，不并行竞态。

## 会话搜索

`session/search` 只读扫描所给 `cwds` 展开后的会话文件（项目连同受管 Worktree、Bot
连同名下会话），仅匹配当前分支上的用户消息与助手回复正文，不搜粘贴附件、思考、
工具参数与输出、已回退分支及废纸篓会话。查询按空白分词且不区分大小写，单条消息
须包含全部词；每个会话只返回最新一条命中、命中条数及 UTF-16 高亮片段，按最近
消息时间倒序截断到 `limit` 并以 `more` 标明是否还有更多，`session/cancel_search`
按 `request_id` 取消进行中的查询。每条命中附带两个定位标识：`turn_id` 为重开会话
后的回合 ID，`message_id` 为命中处或之前最近一条用户消息的投递 ID（旧会话无记录时
省略），客户端在打开的会话里先按 `turn_id` 定位，找不到再按 `message_id` 定位。

## Bot 空闲自动记忆整理

`chui app-server` 为开启 `memory_auto_consolidate` 且未暂停的 Bot 在后台按空闲期与冷却期
（`[bots.memory]` 的 `idle_secs`、`cooldown_secs`，支持经 `config/update` 调整）自动整理
`MEMORY.md`，不提供手动整理 RPC 或命令。整理只扫描该 Bot 主对话与附加会话的已结算回合
（排除派出的项目 Worktree 会话），优先复用主机 `lightweight_model`，未配置时回退 Bot 或
主机默认原生模型（不拉起外部 Runtime，不改变会话标题与提交信息的无回退语义）。显式
`forget` 与经 `fs/write` 手删 `MEMORY.md` 事实行均写入 `.memory-state.json` 遗忘黑名单以防
再生；写回前校验 200 行 / 32 KiB 上限与文件哈希，成功后刷新防误删基线、触发活跃会话热同步，
并向主对话追加 `bot.memory_consolidated` 摘要条目（直播与重放保持一致）。调用
`bots/memory_undo` 可按 `consolidation_id` 校验 `MEMORY.md` 哈希并恢复整理前快照
（已被修改时返回 `conflict` 与哈希详情，传 `force: true` 可强制覆盖；已撤销时幂等返回
`restored`），恢复后同步刷新防误删基线、触发热同步并将主对话摘要更新为已撤销状态。

## Windows MSVC stack

`build.rs` reserves 8 MiB for each CLI binary's main-thread stack with
`/STACK:8388608`. It checks Cargo's target configuration, not the build host, and
emits a binary-only linker argument. Libraries, integration-test executables,
Windows GNU and Unix targets do not receive this setting. The linker retains its
default initial stack commit size.

This provides headroom for polling nested session futures on the main thread;
large search buffers remain heap-allocated. The CLI regression test reads the PE
headers of both binaries to verify their stack reserve.
