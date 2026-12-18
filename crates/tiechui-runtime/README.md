# 外部 Agent Runtime

驱动通过 `Started` 返回当前模型和线程选项，通过 `BackendEvent::Models` 发布模型
目录。执行模式和速度沿用运行时原始值。会话在调用 `Backend::set_runtime_options`
前校验整次提交，在活动分支用 `runtime.options` 记录显式偏好。

重开时只恢复当前 runtime 的选择。某个值不再可用时优先采用线程报告的可用值，
其次用模型默认值。切换模型时保留显式偏好，以便切回原模型后恢复。

Codex 每次 `turn/start` 用 `effort` 和 `serviceTier` 发送当前模型支持的选择。
请求被拒或根线程的 `thread/settings/updated` 回报不同的值时，会话按本轮输入的
`submission_id` 发出 `Error` 和更正后的 `SessionUpdated`，回合记为失败。
恢复上次接受的选项时，保留发送后用户另选的值。

Claude 在握手结束后通过控制请求应用选项，agy 的执行档位由模型 ID 表达。
