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

## 群聊消息与开席

`bots/groups/send` 识别正文中指向当前房间已有消息或发言的 `#序号`。
成员回合完成时为发言取号，自动引用触发消息。静默回合不取号。
`bots/groups/read` 和 `bots/group_event` 返回正文中有效引用的位置。

群聊成员只能在自己的群内回合中使用 `room_post`、`room_read` 和 `room_seat`。原生工具和
内置 MCP 使用相同参数，外部 Runtime 也可凭当前会话凭据运行以下命令。

```sh
chui bot group post "补充说明" --refs 1,2
chui bot group post "可以发布吗？" --intent ask --to 测试
chui bot group post "检查登录流程" --intent handoff --to 开发
chui bot group post "检查通过" --intent done --refs 3
chui bot group post "缺少测试账号" --intent blocked --refs 4
chui bot group read --seqs 1,3
chui bot group read --ancestors-of 3
chui bot group read --since 1
chui bot group seat --from 开发 --brief "检查登录流程"
chui bot group seat --from 开发 --brief "检查注册" --brief "检查退出"
chui bot group seat --name 验收 --brief "核对清单"
```

`post` 返回消息 ID 和房间序号 `seq`。提问和交办的 `to` 接受本房间其他未暂停
成员的名字或席位 ID。只有该成员可以引用请求序号回报。发起者回合结束且同一
根用户消息下的本批结果到齐后，发起者收到一次汇总。读取范围只限当前房间
或子话题，`seqs`、`ancestors_of`、`since` 三选一。`since` 不含起点，传 0 从头读。

`room_seat` 在当前房间开派生席，返回 `seat_ids`。用 `from` 指定源席位的名字或 ID，
`brief` 交办一项任务，`briefs` 列表为每项任务各分叉一席（命令行重复传 `--brief`）。
分叉自己时，等本回合结束后再复制会话。用 `name` 和 `brief` 冷启动一席，默认沿用
开席方的运行配置，可用 `--runtime`、`--model`、`--permission-mode` 指定。每个新席位
收到一条 `handoff`，交办完成或主动回报受阻后自动释放，用户可选择留下。

同一群聊的主房间和子话题默认合计可同时运行 4 个回合。等待审批的回合占用名额，
等待继续的回合不占。用 `bots/groups/update` 把 `max_running_seats` 改为 1–16，
新上限从下一个启动的回合生效。名额用满后，空闲席位的回合按入队顺序启动。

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
生效目标配置。Bot 的外部默认值同样使用 `runtime_options`，工作树派发接受 `--effort`
和 `--service-tier`。原生会话使用 `thinking` 与 `set_thinking`。

## 会话输入队列

`session/submit` 通过 `move_queued`、`edit_queued`、`delete_queued` 和
`send_queued_now` 操作 `message_id`，通过 `set_queue_paused` 设置自动出队。
移动还要给出 `anchor_id`、`position` 和每次操作独有的 `operation_id`。
服务端确认队列操作后，可从 `session/snapshot` 读取更新后的 `queue_updated`。
收到 `-32012` 时按 `data.kind` 处理冲突，目标或锚点离队时刷新队列。

## 会话计划

内置工具 `set_plan` 以独占并发（`Concurrency::Exclusive`）执行，使同一回合内批量
发出的计划更新按调用顺序依次写入 `tiechui.plan` 条目，不并行竞态。

## Windows MSVC stack

`build.rs` reserves 8 MiB for each CLI binary's main-thread stack with
`/STACK:8388608`. It checks Cargo's target configuration, not the build host, and
emits a binary-only linker argument. Libraries, integration-test executables,
Windows GNU and Unix targets do not receive this setting. The linker retains its
default initial stack commit size.

This provides headroom for polling nested session futures on the main thread;
large search buffers remain heap-allocated. The CLI regression test reads the PE
headers of both binaries to verify their stack reserve.
