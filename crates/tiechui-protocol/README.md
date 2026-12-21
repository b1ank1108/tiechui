# 会话协议

`session/open` 使用 `SessionOpenParams`，`cwd` 和 `path` 必须且只能提供一个。
`cwd` 新建会话时记录 `inline_visuals`，`path` 重开时读取会话头。
完整和增量快照都通过 `Snapshot.inline_visuals` 返回创建时的选择。
`session/close` 使用 `SessionCloseParams`，可选 `keep_running` 省略或为 `false`
时按原有规则在最后一个持有者关闭时结束会话，为 `true` 且会话正忙或待审批时仅解除
当前客户端持有并在后台继续运行，待会话空闲且无持有者时自动关闭。

原生模型用 `ModelInfo.thinking_levels` 声明七档中的可选值。
外部模型用 `ModelInfo.runtime_options` 分别声明 `efforts` 和 `service_tiers`。
客户端展示 `RuntimeOption.label` 与可选的 `description`，提交原始 `value`。

`Op::SetRuntimeOptions` 的 `options` 只包含要改的字段。`SessionUpdated` 和
`Snapshot` 的 `runtime_options` 返回完整生效值，未提供的字段表示没有已知值。
原生 `SessionUpdated` 只返回 `thinking`。

`QueueUpdated` 的 `steering`、`follow_up` 和 `paused` 组成完整的待发状态。
`QueuedInput.message_id` 对应送达后的 `UserMessage.message_id`，移动和编辑
保留原始提交 ID、客户端 ID、附件及 `target` 中的模型和选项。
`MoveQueued` 用两个消息 ID 和 `before` 或 `after` 定位，重放时沿用同一
`operation_id`。`Retract.message_ids` 仅用于取回未消费的输入。

群聊的 `BotGroupMessage` 和已发言的 `BotGroupTurn` 共用房间序号 `seq`。
`refs` 列出引用的序号，`ref_spans` 用 UTF-16 下标标出正文中的引用，左闭右开。
`intent` 可取 `ask`、`handoff`、`done`、`blocked`。提问和交办用 `to` 指定目标
`seat_id`，`request_view` 返回状态、结果和停止后到达标记。
交办的 `worktree_session_ids` 记录还在等待完成通知的工作会话，完成后由
Worktree 记录行的 `refs` 保留关联。停止时只有仍在进行的
请求会记录 `request_stop`，其中 `scope` 区分整间停止和单成员停止，
`through_seq` 是当次截断点。`peer_results` 汇总行的 `request_ids` 是请求
消息 ID，`refs` 引用回报消息或结果发言。没有编号发言时引用对应的请求。

`BotGroupUpdateParams.max_running_seats` 调整全群并发上限，范围为 1–16，默认 4。
名额用满时，`BotGroupTurn.status` 保持 `queued`，`queue_reason` 为「并发已满」。
回合开始或停止后，读取结果和事件中省略 `queue_reason`。

协议变更后分别用 `cargo run --locked -p xtask -- schema` 和
`cargo run --locked -p xtask -- typescript` 生成 JSON Schema 与桌面绑定。
