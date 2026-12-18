# 外部 Agent Runtime

驱动通过 `Started` 返回当前模型和线程选项，通过 `BackendEvent::Models` 发布模型
目录。执行模式和速度沿用运行时原始值。会话在调用 `Backend::set_runtime_options`
前校验整次提交，确认后在活动分支记录 `runtime.options`。

重开时只恢复当前 runtime 的选择。某个值不再可用时优先采用线程报告的可用值，
其次用模型默认值。切换模型时保留显式偏好，以便切回原模型后恢复。
Claude 在握手结束后通过控制请求应用选项，agy 的执行档位由模型 ID 表达。
