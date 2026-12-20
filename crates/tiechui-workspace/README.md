# 工作区与 Bot

Bot 的 `bot.json` 保存默认 runtime 和模型。原生会话的默认思考档使用 `thinking`。
外部会话的默认模式和速度分别使用 `runtime_options.effort`、
`runtime_options.service_tier`。切换 runtime 时清除上一个 runtime 的模型和选项，
再应用本次显式提供的默认值。

群聊日志保存房间序号和引用关系。读取历史时先按消息 ID 合并快照，再从完整
房间推导请求结果，最后分页并计算引用位置。`request_view`、`ref_spans`、
`mention_spans` 和实时排队原因 `queue_reason` 只随读取结果或事件返回，追加快照时清除。

群聊回合按 `refs` 向上查找触发消息的祖先，优先保留距离最近的全文，再按
序号升序展示。其他未读消息和发言只列首行，最多 120 个字符。引用围栏及其
内容合计不超过 24,000 个字符。`room_read` 使用相同的署名、围栏和字符预算。
