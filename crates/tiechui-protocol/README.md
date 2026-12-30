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

`QueueUpdated` 的 `steering`、`follow_up`、`paused` 及暂停时的 `pause_reason`（`user` 或 `turn_failed`，未暂停时省略）组成完整的待发状态。
`QueuedInput.message_id` 对应送达后的 `UserMessage.message_id`，移动和编辑
保留原始提交 ID、客户端 ID、附件及 `target` 中的模型和选项。
`MoveQueued` 用两个消息 ID 和 `before` 或 `after` 定位，重放时沿用同一
`operation_id`。`Retract.message_ids` 仅用于取回未消费的输入。

协议变更后分别用 `cargo run --locked -p xtask -- schema` 和
`cargo run --locked -p xtask -- typescript` 生成 JSON Schema 与桌面绑定。

Bot 元数据 `BotRecord` / `BotDiskRecord` 含 `memory_auto_consolidate`（默认 `false`，
经 `BotUpdateParams` 开关）。主对话的自动整理摘要条目类型为 `bot.memory_consolidated`，
载荷结构为 `BotMemoryConsolidatedData`；一键撤销使用 `bots/memory_undo`（参数
`BotMemoryUndoParams`，返回 `BotMemoryUndoResult` 及状态 `BotMemoryUndoStatus`）。
