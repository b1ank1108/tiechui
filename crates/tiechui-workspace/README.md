# 工作区与 Bot

Bot 的 `bot.json` 保存默认 runtime 和模型。原生会话的默认思考档使用 `thinking`。
外部会话的默认模式和速度分别使用 `runtime_options.effort`、
`runtime_options.service_tier`。切换 runtime 时清除上一个 runtime 的模型和选项，
再应用本次显式提供的默认值。

统一任务存储位于 `$TIECHUI_HOME/tasks/`，按项目（`project`）与单 Bot（`bot`）归属
分文件保存。遍历全量任务与校验任务文件时，磁盘上遗留的已下线 `bot_group` 任务文件
会被静默跳过，原文件不被修改或删除。

Bot 授权存在 `$TIECHUI_HOME/bots/grants.json`（权限 `0600`），分别记录按项目与按会话的权限上限（`rules`、`auto`、`yolo`）。文件缺失时视为没有任何授权，内容无效时拒绝读取与写入且不覆写原文件；首次生成会为既有 Bot 按已打开项目各写入一条 `auto` 授权（无既有 Bot 时写入空列表），删除 Bot 或会话时一并清理对应授权。

每个 Bot 的自动记忆整理状态存在 `$TIECHUI_HOME/bots/<slug>/.memory-state.json`
（权限 `0600`，与 `MEMORY.md` 共用 `.memory.lock` 互斥锁），保存 `version: 1`、各会话扫描游标、
去重且有上限的遗忘黑名单（`explicit_forget` / `manual_delete`）、上次整理时间戳以及最近一次整理前快照与 SHA-256 哈希。
