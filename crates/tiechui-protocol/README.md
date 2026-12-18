# 会话协议

原生模型用 `ModelInfo.thinking_levels` 声明七档中的可选值。
外部模型用 `ModelInfo.runtime_options` 分别声明 `efforts` 和 `service_tiers`。
客户端展示 `RuntimeOption.label` 与可选的 `description`，提交原始 `value`。

`Op::SetRuntimeOptions` 的 `options` 只包含要改的字段。`SessionUpdated` 和
`Snapshot` 的 `runtime_options` 返回完整生效值，未提供的字段表示没有已知值。
原生 `SessionUpdated` 只返回 `thinking`。

协议变更后分别用 `cargo run --locked -p xtask -- schema` 和
`cargo run --locked -p xtask -- typescript` 生成 JSON Schema 与桌面绑定。
