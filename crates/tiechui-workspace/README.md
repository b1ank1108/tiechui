# 工作区与 Bot

Bot 的 `bot.json` 保存默认 runtime 和模型。原生会话的默认思考档使用 `thinking`。
外部会话的默认模式和速度分别使用 `runtime_options.effort`、
`runtime_options.service_tier`。切换 runtime 时清除上一个 runtime 的模型和选项，
再应用本次显式提供的默认值。

群聊日志保存房间序号和引用关系。读取历史时先按消息 ID 合并快照，再从完整
房间推导请求结果，最后分页并计算引用位置。`request_view`、`ref_spans` 和
`mention_spans` 只随读取结果或事件返回，追加快照时清除。
