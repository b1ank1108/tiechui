<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/logo-dark.svg">
    <img src=".github/assets/logo.svg" width="130" alt="Tiechui">
  </picture>
</p>

<h1 align="center">铁锤 · Tiechui</h1>

<p align="center">
  用 Rust 写的终端编程代理。<br>
  一个二进制，以 <code>chui</code> 和 <code>tiechui</code> 两个名字安装，提供交互式终端界面、无界面的 <code>exec</code> 和 JSON-RPC <code>app-server</code>。
</p>

<p align="center">
  <img alt="Rust 1.95" src="https://img.shields.io/badge/Rust-1.95-8fa8c9?style=flat-square&logo=rust&logoColor=white">
  <img alt="macOS | Linux | Windows" src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-a99ccf?style=flat-square">
  <img alt="Anthropic · OpenAI · Gemini" src="https://img.shields.io/badge/wires-Anthropic%20%C2%B7%20OpenAI%20%C2%B7%20Gemini-8fb996?style=flat-square">
  <a href="LICENSE"><img alt="AGPL-3.0" src="https://img.shields.io/badge/license-AGPL--3.0-d6b07a?style=flat-square"></a>
</p>

<p align="center">
  <a href="README.md">English</a> · <b>简体中文</b> · <a href="https://tiechui-f0d.pages.dev/">官网</a>
</p>

<p align="center">
  <img src=".github/assets/tui.png" width="720" alt="终端里的 chui：会话头、一轮带工具调用、diff 和后台 shell 的对话、输入框、auto 模式下的状态行与后台活动行">
</p>

## 亮点

- **四种 provider 协议。** Anthropic Messages、OpenAI Chat Completions、OpenAI Responses 与 Google Gemini，含兼容网关。
- **可回退与分叉的会话。** 追加写入的 JSONL，支持分支、恢复、分叉、压缩、逐文件补丁回退，以及受管 Worktree 里的整目录隐藏 Git 快照。
- **权限闸门。** 对工具、shell 命令、路径和 MCP 调用的规则，分三种模式：`rules`、`auto`（由模型审查规则本会询问的调用）和 `yolo`。
- **后台 shell 与子代理。** 长耗时命令和子代理在后台运行（子代理默认后台执行，支持共享提示缓存的分叉子代理与跨 Runtime 派发），结束时唤醒父会话。
- **基于 `tiechui-module-api` 的模块。** 提问、旁聊、目标、定时提示、子代理、技能、提示模板、hooks、MCP、延迟发现 `tool_search` 和可编程工具调用（`run_code`）。
- **桌面端 `app-server` 与外部 Runtime。** 通过 stdio 或 Unix 套接字提供多客户端 JSON-RPC 服务，在同一套会话协议下运行原生 `chui` 与 Codex、Claude Code、Antigravity（`agy`），支持中途切换 Runtime、内置本地 MCP 网关、会话计划清单、内嵌可视化、消息队列、统一任务与 Bot 群聊房间。

交互界面、`exec` 和原生 `app-server` 会话共用同一个会话 actor、provider、工具、权限和模块。

[快速开始](#快速开始) · [安装](#安装) · [配置](#配置) · [使用](#使用) ·
[界面一览](#界面一览) · [权限](#权限与信任) · [扩展](#扩展) · [开发](#开发) ·
[状态](#状态) · [许可证](#许可证)

## 快速开始

```sh
npm i -g @tiechui/cli
chui
```

还没有配置 provider 时，`chui` 会依次询问服务、地址、密钥和模型，列出服务提供的模型，
用一次请求验证后把结果存进 `~/.tiechui`。之后用 `chui setup` 添加更多 provider。

## 安装

支持 macOS、Linux 和 Windows (x64)。内容搜索使用 ripgrep，npm、安装脚本和发布压缩包都自带一份；
文件发现和 `@` 补全是内置的。
Windows 上 bash 工具通过 [Git for Windows](https://git-scm.com/download/win) 的
Git Bash 运行；自动找不到时设置 `TIECHUI_GIT_BASH_PATH`。

**npm。**

```sh
npm i -g @tiechui/cli
```

Node 16 及以上运行对应平台的原生构建，由 npm 作为可选依赖安装。pnpm、yarn 和 bun 同样可用。

**macOS 和 Linux。**

```sh
curl -fsSL https://github.com/b1ank1108/tiechui/releases/latest/download/install.sh | sh
```

它用 `SHA256SUMS` 校验压缩包，把 `chui` 和 `tiechui` 装进 `~/.local/bin`，
自带的 `rg` 放在 `~/.local/libexec/tiechui`，不会替换你已有的 `rg`。
设置 `TIECHUI_VERSION` 可固定版本，`TIECHUI_INSTALL_DIR` 可换安装目录；
这时 `rg` 放在该目录上一级的 `libexec/tiechui`。

**Windows (PowerShell)。**

```powershell
irm https://github.com/b1ank1108/tiechui/releases/latest/download/install.ps1 | iex
```

它把 `chui.exe`、`tiechui.exe` 和自带的 `rg.exe` 装到 `%LOCALAPPDATA%\Programs\tiechui`，
并把该目录加入用户 `Path`，同样的变量适用。

从源码构建需要通过 rustup 安装的 Rust（仓库固定 **1.95.0**，含 rustfmt 和 clippy）、Git 和 C 编译器（编译 `modules/ptc` 内嵌的 QuickJS 引擎时需要）。

**从源码安装。** `cargo install --locked --path crates/tiechui-cli --root <prefix>`
会把 `chui` 和 `tiechui` 装进 `<prefix>/bin`，不含 `rg`：内容搜索改用 `PATH` 或
`~/.tiechui/bin` 里的 `rg`。开发时用
`cargo run --locked --bin chui -- --help` 免安装运行。

**从源码仓库托管安装（macOS 和 Linux）。** 用 `cargo xtask dist` 构建 tarball，
或从 GitHub Release 下载，然后：

```sh
cargo xtask install tiechui-VERSION-TARGET.tar.gz --prefix ~/.local
~/.local/bin/chui doctor --prefix ~/.local
cargo xtask uninstall --prefix ~/.local
```

安装器没有默认 prefix。它会：

- 校验压缩包及其清单，包括自带的 `rg`，但不安装它（内容搜索使用 `PATH` 上的 `rg`）；
- 在 `<prefix>/.tiechui-install/` 记录自己拥有的每个二进制的哈希；
- 拒绝替换不是它安装的命令，包括 `cargo install` 装的副本；
- 修复被移动或不完整的安装；
- 通过日志回滚中断的安装。

安装从不触碰 profile 或会话。`cargo xtask verify-release` 对候选版本跑完整的发布检查。

## 配置

profile 目录是 `$TIECHUI_HOME`，默认 `~/.tiechui`：

| 路径 | 内容 |
| --- | --- |
| `config.toml` | 模型选择、模块、权限、MCP 服务器、界面 |
| `providers.toml` | provider 及其模型 |
| `sessions/` | 会话日志，按工作目录分组 |
| `trust.json` | 项目信任决定 |
| `mcp-oauth/` | MCP OAuth 令牌（0600） |
| `agents/`、`themes/` | 用户子代理定义、额外的 `.tmTheme` 文件 |
| `state/` | 回退、压缩、子代理与可编程工具存储状态 |
| `worktrees/` | 受管 Git 会话 Worktree 与登记表 |
| `bots/`、`bot-groups/` | Bot 定义、`MEMORY.md` 与群聊房间日志 |
| `run/` | 守护进程 Unix 套接字（`app-server.sock`）、PID 与临时 `0600` 运行配置 |

配置层按以下顺序应用：

1. 内置默认值；
2. `~/.tiechui/config.toml`；
3. 最近项目的 `.agents/config.toml`（或 `.claude/config.toml`）；
4. CLI 参数。

项目文件向上查找到 Git 根目录，在你信任项目之前会被忽略。provider 只来自
`~/.tiechui/providers.toml`，项目层和 CLI 层都不能添加或修改。没有内置模型目录，
每个模型都要自己声明。

最近的配置优先；同一目录下 `.agents/config.toml` 优先于 `.claude/config.toml`，
两者都使用 Tiechui 的 TOML schema。支持的 hooks 也可以来自 `.claude/settings.json`
和 `.claude/settings.local.json`；其他 Claude 设置不会导入。项目里的 `.tiechui/`
资源会被忽略。用户 profile 始终是 `$TIECHUI_HOME`（默认 `~/.tiechui`）。

[examples/config.toml](examples/config.toml) 列出了所有支持的配置字段及说明，
[examples/providers.toml](examples/providers.toml) 对 provider 做了同样的事。
未注释的条目保持默认行为；可选设置和非默认示例都被注释掉了。`chui setup` 会替你写出
下面的最小配置：声明你自己的端点和模型，然后选中它。

`~/.tiechui/providers.toml`，每个顶层表是一个 provider：

```toml
[gateway]
wire = "openai-completions"            # 或 "openai-responses"、"anthropic-messages"、"google-gemini"
base_url = "https://gateway.example"   # 没有版本段时自动补 /v1（Gemini 补 /v1beta）
api_key_env = "GATEWAY_API_KEY"        # 或 api_key = "..." 直接写入密钥

[gateway.compat]                       # 仅用于非 OpenAI 服务
thinking_format = "deepseek"
max_tokens_field = "max_tokens"
requires_reasoning_content_on_assistant_messages = true

[[gateway.models]]
id = "example-model"
context_window = 400000
max_output = 131072
reasoning = true
images = true
```

`~/.tiechui/config.toml`：

```toml
model = "gateway/example-model"        # <provider>/<model id>
thinking = "high"                      # off | minimal | low | medium | high | xhigh | max

[tui]
theme = "automatic"                    # 跟随终端背景

[modules]
# goal = false                         # 所有内置模块默认开启
```

- 省略 `base_url` 时，按协议默认为 `https://api.anthropic.com`、
  `https://api.openai.com` 或 `https://generativelanguage.googleapis.com`。
  地址后总会补上 `/v1`（`google-gemini` 补 `/v1beta`）与协议路径；以 `#` 结尾则原样请求，
  如 `https://open.bigmodel.cn/api/paas/v4/chat/completions#`。
- `compat` 表让请求适配 DeepSeek 风格推理网关等服务。模型自己的 `compat` 表可以
  覆盖单个字段，适用于混合多个模型家族的网关。
- 思考级别会被限制在模型 `thinking_levels` 声明的范围内。`openai-responses` 关闭思考时发送
  effort `none`；不支持它的模型可把 `off` 映射为 `"minimal"` 或标记为 `false`。
- 模型还可以设置 `cache_retention`、`prices`，Anthropic 上还有 `fallback_models`。
- `[network]` 为模型和 MCP 请求设置代理、绕过代理的主机和额外的 CA 证书文件。仅从 `~/.tiechui/config.toml` 读取的用户级配置还包括 `lightweight_model`、`[sessions]`（`archive_after_days`）、`[retention]`（子代理输出归档的天数与容量上限）、`[skills]`（`disabled`、`omit_descriptions`）、`[claude]`（`idle_compaction`）、`[terminal]`、`[worktrees]` 自动清理策略、`[bots]` 以及 `[tui]`（`copy_on_select`）。`[session]` 可选设置单回合 `max_tool_steps` 和 `max_turn_duration_sec`，已信任项目配置还可声明 `[worktrees] post_create_script`。

每个 provider 的密钥来自 `providers.toml` 里的 `api_key`，或 `api_key_env` 指定的
环境变量，二者不能同时使用。直接写入的密钥不会进入工具继承的环境；用 `chmod 600`
保护该文件，`chui doctor` 会检查。Tiechui 自己不加载任何密钥文件，所以使用
`api_key_env` 时要在启动 `chui` 的 shell 里导出变量。
[schema/config.json](schema/config.json) 和 [schema/providers.json](schema/providers.json)
是完整的键参考，[crates/tiechui-providers](crates/tiechui-providers/README.md)
介绍协议兼容性。

## 使用

```sh
chui                                         # 交互全屏界面，当前目录
chui --no-alt-screen                         # 行内模式，保留终端原生滚动
chui --cwd ~/src/app --model gateway/example-model --thinking high
chui --mode auto                             # 本次运行的权限模式
chui --yolo                                  # --mode yolo 的快捷写法
chui --resume                                # 选择已保存的会话
chui --resume SESSION_ID
chui exec "Explain the failing tests"        # 无界面运行，打印回答
echo "Review this diff" | chui exec -        # 从标准输入读取提示
chui exec "Continue" --resume SESSION_ID --json --approval allow-listed
chui app-server --socket ~/.tiechui/run/app-server.sock   # 多客户端守护进程
chui app-server --connect ~/.tiechui/run/app-server.sock  # 将 stdio 桥接到守护套接字
```

`chui exec` 接受：

- `--model`、`--thinking`、`--mode`、`--yolo` 和 `--cwd`；
- 提示文本、`-`（从 stdin 读取），或在管道输入时省略；
- `--resume ID`（无界面恢复必须给 ID）；
- `--json`，打印协议事件；
- `--approval`，见[权限与信任](#权限与信任)。

其他子命令（均支持 `--help`）：

- `setup`、`doctor`、`trust`、`skills`、`hooks` 和 `mcp` 管理供应商、健康检查、项目信任、技能、hooks 以及 MCP 状态与 OAuth 登录。
- `home relocate --from 旧目录 [--profile 目标目录] [--json]` 在迁移 `$TIECHUI_HOME` 后原子改写会话头、编码会话目录、Worktree 登记表、Bot 群聊日志与回退清单中的绝对路径。
- `bot` 在活跃 Bot 会话中执行自主协作命令：`bot session list|read|send|stop`、`bot memory forget`、`bot worktree start|list|send|stop|approve` 以及 `bot group post|read|seat`。
- `task` 在活跃会话中按项目、Bot 或群聊范围查询、创建与更新统一任务（`list`、`show`、`add`、`update`）。
- `app-server` 通过 stdio 或 Unix 域套接字（`--socket` / `--connect`）向桌面客户端提供 JSON-RPC 服务，涵盖工作区文件、Git（状态、diff、提交图、提交操作与暂停中的合并/变基/cherry-pick/revert 继续与中止）、GitHub PR/CI 追踪、终端、受管 Worktree、用量统计、外部 Runtime、Bot、Bot 群聊、统一任务与用户设置，TypeScript 契约生成在 [schema/app-server.ts](schema/app-server.ts)。见 [crates/tiechui-cli](crates/tiechui-cli/README.md)。

内置工具包括 `read`、`write`、`edit`、`grep`、`find` 和 `bash`，管理后台命令的
`shell_list`、`shell_output` 和 `shell_stop`，维护会话清单的 `set_plan`，以及开启内嵌可视化时的
`write_visual`。模块和 MCP 服务器会添加更多工具（如 `subagent*`、`tool_search`、`call_tool`、`run_code`、`task_*`、`room_*`）。

### 按键

默认在终端备用屏运行全屏对话，支持滚轮与 PageUp/PageDown 滚动，以及拖选、双击选词、三击选行并通过 OSC 52 复制（`tui.copy_on_select` 默认开启）。传入 `--no-alt-screen` 可切换为保留终端原生滚动的行内模式。

| 按键 | 动作 |
| --- | --- |
| Enter | 发送。回合运行中时，排队一条引导，在下一次工具调用后送达 |
| Tab | 排队一条后续消息；补全菜单项 |
| Ctrl+Enter | 跳过菜单补全直接发送。回合运行中时，中断当前回合并发送队首消息（保留草稿）或当前草稿 |
| Shift+Enter、Ctrl+J | 换行 |
| Up / Down | 输入历史 |
| Alt+S | 暂存或恢复草稿 |
| Ctrl+B | 将正在前台运行的 `bash` 命令或前台 `subagent` 派发原地转入后台（输入框为空时） |
| Esc | 停止运行中的回合（或清除选区、回到底部）。空闲时按两次清空草稿；输入框为空时按两次打开回退 |
| Ctrl+O | 展开的对话记录（滚动、选择、复制） |
| Ctrl+Home / Ctrl+End | 全屏对话中跳到开头或最新输出 |
| Ctrl+V | 附加剪贴板图片（PNG、JPEG、GIF、WebP，最大 20 MiB） |
| Ctrl+/ | 在主对话和旁聊（`/btw`）之间切换 |
| Alt+Left / Alt+Right | 打开子代理查看器（输入框为空时） |
| Ctrl+C | 复制当前选区，或清空输入；再按一次退出。输入框为空时 Ctrl+D 退出 |

在输入框中：

- `/` 在输入框上方打开命令：Tab 补全，Enter 执行。
- `@` 查找文件和目录。Tab 进入目录；Enter 插入 `@path` 引用。Shift+Tab 切到 All，包含 MCP 服务器、技能和任务。
- `$` 按名称或描述选择技能；Tab/Enter 插入绑定的引用。发送消息时才加载技能说明。
- `!command` 经过权限闸门运行 shell 命令。和模型的命令一样，它会出现在 `/shells` 里，也可以转入后台。

输入框下方的状态行左侧显示模型、目录和分支，右侧显示权限模式（非 `rules` 时）和
剩余上下文。只有后台有东西在运行时（shell、子代理、目标或定时任务）才会出现第二行。
`/statusline` 选择显示项。见 [crates/tiechui-tui](crates/tiechui-tui/README.md)。

### 斜杠命令

| 命令 | 用途 |
| --- | --- |
| `/model [provider/id]`、`/thinking [level]` | 切换模型或思考级别，并保存为新会话的默认值 |
| `/new`、`/resume`、`/retry` | 新会话、已保存的会话、重试失败的请求 |
| `/reload` | 重新加载配置、上下文文件、技能、提示模板、MCP 和 hooks |
| `/compact [instructions]` | 立即总结较早的上下文 |
| `/context [system\|tools\|injections\|messages\|cache]` | 查看发送给模型的内容 |
| `/rewind [detach]` | 把代码、对话或两者恢复到更早的回合 |
| `/btw [question]`、`/btw model [provider/id]` | 基于主上下文快照的旁路提问 |
| `/goal [objective]`、`/goal edit\|pause\|resume\|clear` | 空闲时继续推进的持久目标 |
| `/loop [interval] <prompt>`、`/cron-list`、`/cron-delete <id>` | 立即并按间隔运行提示；列出或取消定时任务 |
| `/subagents [background\|stop <id>]` | 子任务及其输出；将前台派发转入后台或停止子任务 |
| `/shells [output\|background\|stop <id>]` | shell 任务：查看输出、把运行中的命令转入后台、停止 |
| `/permissions [rules\|auto\|yolo\|show]` | 切换模式并保存为默认值，或查看规则、授权和最近的决定 |
| `/status` | 模块状态、配置路径、诊断 |
| `/trust [allow\|deny]` | 项目信任 |
| `/skills` | 把技能插入草稿；界面外用 `chui skills list` |
| `/mcp`、`/hooks` | 集成视图 |
| `/theme`、`/statusline` | 语法主题选择器、状态行显示项 |
| `/help`、`/quit` | 快捷键、退出 |

禁用模块会移除它的命令。[提示模板](#技能提示模板上下文文件和-hooks)可以添加命令。

### 功能

- **后台 shell。**
  - 模型对服务器、监听器等命令给 `bash` 设置 `background: true`，半秒后拿到任务 ID 和这段时间的输出（命令已结束则直接拿到完整结果），命令结束时会收到结构化唤醒通知；`shell_output` 读取后续输出，`shell_stop` 停止。超时仍然生效。
  - 输入框为空时按 `Ctrl+B` 可把前台运行中的 `bash` 转入后台。`/shells` 列出运行中和最近的命令，面板里 `b` 转入后台，`x` 停止，Enter 查看输出，Esc 关闭。
  - 后台任务随会话结束。子代理只能在前台运行命令。

  [modules/exec](modules/exec/src/lib.rs)
- **回退。**
  - 逐文件补丁回退会在恢复前预览 `write`、`edit` 追踪到的改动，并保留被放弃的分支；shell 命令或外部程序做的修改不在补丁范围内。
  - 在受管 Git 会话 Worktree 以及目录独占的外部 Runtime 会话中，Tiechui 在每轮前以原始字节写入隐藏 Git 树快照（`refs/tiechui/checkpoints/...`），不触碰用户暂存区，支持整目录还原与单轮撤销。

  [modules/rewind](modules/rewind/README.md)
- **旁聊。**
  - `/btw` 在主上下文的冻结参考副本上使用工具。读取和搜索是允许的；修改工作区需要
    旁聊中明确提出，且仍经过正常权限。文件系统是共享的。
  - Ctrl+S 把最后一条回答分享到主对话。
  - 除此之外，旁聊在重新加载或重启时丢弃。

  [modules/btw](modules/btw/README.md)
- **目标。**
  - 目标存在于当前分支上，空闲时可以让代理继续工作。
  - Esc 或 Ctrl+C 暂停目标。重启后等待输入或 `/goal resume`。

  [modules/goal](modules/goal/README.md)
- **定时提示。**
  - `/loop 5m <prompt>` 立即运行提示，之后在会话空闲时每 5 分钟运行一次。
  - 模型可以用本地时间的 cron 表达式安排一次性或周期性提示。
  - 任务只存在于会话中，除非保存到已信任项目的 `.agents/scheduled_tasks.json`；周期任务 7 天后过期。

  [modules/loop](modules/loop/README.md)
- **压缩。**
  - 原生压缩在接近上下文上限和可恢复的溢出时运行。
  - 区间压缩添加 `context_status`、`compact_history`、`search_history` 和 `read_history` 工具。
  - 会话日志永远不会被改写。

  [modules/compaction](modules/compaction/README.md)
- **子代理。**
  - `subagent` 默认后台运行（传 `background: false` 时前台等待；按 `Ctrl+B` 或执行 `/subagents background <id>` 可将前台派发原地转入后台）。后台子任务结束后以指针通知（`result_id`）唤醒父会话，`chui exec` 会等全部后台子代理结算后再退出。
  - 省略 `agent` 运行默认通用子代理；传入 `agent` 加载 profile 或项目 `agents/*.md` 中的自定义代理；设置 `fork: true` 可分叉父会话上下文前缀以复用提示缓存。
  - 任务可按需覆盖 `model`（`<provider>/<id>` 或 `inherit`）、`thinking`、`runtime`（`codex`、`claude`、`agy` 或原生 `chui`）和外部 `runtime_options`。配套工具 `subagent_send`、`subagent_result`、`subagent_stop` 与 `subagent_list` 支持续聊、读取结果、停止和列举。
  - 一次派发可以是单个任务、最多 8 个任务的并行批次或顺序链。整个会话最多同时运行 8 个子任务，超出部分排队等待。子代理继承父策略并做权限档单调钳制（不高于父会话档位），拥有各自的子会话和临时授权。

  [modules/subagents](modules/subagents/README.md)
- **工具搜索与可编程工具调用。**
  - `tool_search` 和 `call_tool` 在 MCP 工具定义体积超过上下文窗口 10%（未知窗口时 20,000 token）时延迟加载目录。模型可按精确 `names` 或本地 BM25 `query`（支持 ASCII 分词与中日韩二元组）按需检索，不膨胀请求中的工具数组。
  - `run_code` 在内嵌 QuickJS 引擎（64 MiB 堆、30 秒 JS 执行预算、无直接文件系统和网络访问）中运行异步 JavaScript，通过 `tools.<name>` 批量调用工具，并可用 `store`、`load`、`storeKeys`、`storeDelete` 在当前会话持久化 JSON 数据。

  [modules/tool-search](modules/tool-search/README.md) · [modules/ptc](modules/ptc/README.md)
- **外部 Agent Runtime、切换、分叉与回退。**
  - `chui app-server` 在同一套会话协议下驱动外部 CLI（`codex`、`claude`、`agy`）。`runtimes/models` 可在打开会话前预拉模型目录和各模型的 `runtime_options`（`effort`、`service_tier`、Claude Ultracode），不落盘会话文件。
  - `Op::SwitchRuntime` 支持空闲会话在同主机不同 Runtime 之间中途切换，并生成确定性上下文交接（`full_thread_summary` 或 `delta_since_target_last_seen`）。
  - 外部会话支持分叉、编辑重发与回退，优先走各驱动原生接口（Codex 的 `thread/fork` 与 `thread/revert`、Claude Code 的 `--resume-session-at` 与 `--fork-session`、agy 的 ACP `session/fork`），无法原生处理时新开线程全量交接。`session/check_holder` 可检测外部会话 ID 是否正被其他独立终端进程持有。

  [crates/tiechui-runtime](crates/tiechui-runtime/README.md)
- **内置 MCP 网关。**
  - `chui app-server` 启动本地 Streamable HTTP MCP 服务端（`127.0.0.1:0/mcp`），为每个打开的外部会话签发独立 Bearer Token，按驱动原生方式注入（Codex 经 `TIECHUI_MCP_TOKEN` 环境变量、Claude Code 经 `0600` 临时 `--mcp-config` 文件、agy 经 ACP `mcpServers`），不在命令行参数中携带令牌。
  - 核心工具（`subagent*`、`set_plan`、`task_list`、`task_get`、`task_add`、`task_update`、`tool_search`）默认直接暴露；较重的 `bot_*` 与 `room_*` 工具在 Bot 会话中直接开放，其余会话通过 `tool_search` 按需发现。

  [crates/tiechui-cli](crates/tiechui-cli/README.md)
- **会话计划清单、内嵌可视化与消息队列。**
  - **会话计划清单。** 原生/内置 MCP 的 `set_plan`、Claude 的 `TodoWrite`、Codex 的 `turn/plan/updated` 与 agy 的 ACP 计划统一发布 `tiechui.plan`，按 `(source, agent_id, plan_id)` 隔离并在重开时回放。
  - **内嵌可视化。** `session/open` 传入 `inline_visuals: true` 时为会话创建私有 `visuals/` 目录并启用 `write_visual`（及外部 Runtime 对应说明），支持生成单页自包含 HTML（最大 512 KiB），正文以 `::tiechui-visual{file="..." title="..."}` 引用，严格经 `session/visual_read` 读取。
  - **消息队列与增量同步。** 原生与外部会话按稳定 `message_id` 将待发队列落盘到会话 JSONL，支持幂等重排 `move_queued`（`operation_id`）、原地编辑 `edit_queued`、删除 `delete_queued`、暂停自动出队 `set_queue_paused`、单条立即发送 `send_queued_now` 和同配置批量发送 `send_all_queued`，重启或断线后自动对账。`app-server` 还支持基于游标的断线增量续传（`resume_token` / `since_seq`）、大工具输出（> 16 KiB）与内联图片的按需延迟加载（`defer_outputs`、`defer_images`），以及 `session/close` 的 `keep_running: true` 后台保活。

  [crates/tiechui-protocol](crates/tiechui-protocol/README.md)
- **Claude 提示缓存倒计时与空闲压缩。**
  - Claude 主会话的实时请求发布 `tiechui.prompt_cache`，按实测缓存写入上报 TTL（含 5 分钟写入时为 300 秒，仅 1 小时写入时为 3,600 秒），供客户端显示缓存倒计时。
  - 用户级可选配置 `[claude] idle_compaction = true`（默认关闭）会在空闲的 1 小时缓存会话达到 200,000 token 时，于第 54 分钟尝试一次空闲 `/compact`。

  [examples/config.toml](examples/config.toml)
- **统一任务、Bot 与 Bot 群聊消息图谱。**
  - **统一任务**覆盖项目、Bot 和群聊三种范围（状态 `todo | in_progress | in_review | done | canceled`，支持优先级、标签与步骤清单），通过 `chui task`、原生/MCP `task_*` 工具和 `app-server` RPC 读写，永久删除仅限客户端操作。
  - **Bot** 在 `bot.json` 保存默认 Runtime、模型和选项（`thinking` 或 `runtime_options`），以 `MEMORY.md` 持久化记忆，并可通过 `chui bot worktree` 跨项目派发受管 Worktree 工作会话。
  - **Bot 群聊房间**维护带序号的消息图谱（`seq`、`#N` 引用以及 24,000 字符预算内的祖先因果链回溯）和结构化意图（`ask`、`handoff`、`done`、`blocked`），通过 `room_post`、`room_read`、`room_seat` 和 `chui bot group` 操作。成员可分叉或冷启动派生席位（完成后自动释放）、按席位覆盖模型，并受全群并发回合上限（`max_running_seats`，1–16，默认 4）控制。

  [crates/tiechui-workspace](crates/tiechui-workspace/README.md) · [crates/tiechui-cli](crates/tiechui-cli/README.md)

## 界面一览

[官网](https://tiechui-f0d.pages.dev/)文档里的
[界面一览](https://tiechui-f0d.pages.dev/docs.html#ui-transcript)逐屏展示终端界面，
覆盖深色和浅色主题、80 和 40 列以及三种色彩级别，由 TUI 快照测试逐格渲染。官网不在本仓库维护。

## 权限与信任

权限是**规则闸门，不是操作系统沙箱**。

- **检查什么。** 每次工具调用、shell 命令（用 tree-sitter 解析）、路径和 MCP 调用都经过
  拦截器。一旦放行，程序就以 Tiechui 的完整用户权限运行，并继承它的环境，包括已导出的
  provider 密钥。
- **规则。** 每条规则有 `surface`、`pattern`、`action`（`allow`、`ask` 或 `deny`），
  deny 可附 `reason`。同一 surface 内最后匹配的规则生效，显式 deny 总是优先。
- **默认值。** 读取和搜索工具、会话工具、MCP 元数据和只读 shell 命令被允许；其余都会询问。
  设置 `permissions.rules = []` 会去掉默认的工具放行。
- **询问。** 你可以允许一次、在本会话内允许所示范围，或拒绝。恢复会话时不恢复会话授权。

**模式**决定规则本会询问的调用如何处理：

| 模式 | 行为 |
| --- | --- |
| `rules`（默认） | 询问你 |
| `auto` | 工作区内的编辑，以及服务端标注了 `readOnlyHint` 的 MCP 工具直接放行。其余调用由会话模型的一次性请求审查；如果在用户级配置里设置了 `permissions.classifier_model`（`<provider>/<id>`），改由该模型审查。审查方能看到你的消息和本会话最近的调用，看不到调用输出。通过的调用运行，被拦的调用把原因返回给模型。连续拦截 3 次或本会话累计 20 次，或没有模型可用时，改为询问你。宽泛的 `bash` 放行（`*`、解释器、`npm run` 等）会被忽略，这些命令同样要审查 |
| `yolo` | 批准询问（含受保护路径写入和显式 `ask` 规则），对失效关闭规则不弹框直接拒绝，并自动拒绝 MCP elicitation |

模式可以在用户配置的 `permissions.mode` 中设置（项目配置不能设置），也可以用 `--mode`
或 `--yolo` 指定单次运行而不修改 `config.toml`（`--yolo` 与 `--mode` 互斥，在
`chui exec` 中还与显式传入的 `--approval` 互斥）。`/permissions <mode>` 切换当前会话，
并把模式保存到 `permissions.mode`，保存的 `yolo` 会对之后的每个会话生效，直到再切换回来。
显式 `deny` 规则在任何模式下都生效。写入**受保护路径**在 `rules` 和 `auto` 下会询问，
除非有用户 `protected_path` 规则放行：`.git`、`.husky`、`.agents`、`.claude`、`.tiechui`、
`.vscode`、`.idea`、`~/.config/git`、shell 配置文件、`.gitconfig`、`.mcp.json` 和 `.env` 文件。
`yolo` 会批准受保护路径写入和显式 `ask` 规则，自动拒绝 MCP elicitation，同时保留
`request_user_input` 以及目录和 hooks 的信任确认。无效的项目权限规则会失效关闭，
在 `rules` 和 `auto` 下询问你，在 `yolo` 下不弹框立即拒绝。

无界面运行通过 `--approval` 选择：

| 值 | 行为 |
| --- | --- |
| `allow-listed`（默认） | 仍需要你决定的调用以工具错误失败 |
| `deny` | 拒绝所有被拦截的调用 |
| `yolo` | 未指定 `--mode` 时等同于 `--mode yolo` |

`chui trust allow|deny|status --cwd DIR`（或 `/trust`）决定是否加载项目的 `.agents/`
配置、规则、技能、提示模板和 hooks，并兼容 `.claude/`。命令 hooks 有各自的审批。
见 [modules/permissions](modules/permissions/README.md)。

`chui` 第一次打开含有这些文件的项目时会询问，并按 Git 根目录保存答案。之后对新增或
变更的命令 hooks 还会询问。主目录及其上级目录不会这样保存，因为下面所有项目都会继承；
在那里请使用 `chui trust allow`。`chui exec` 从不询问：它跳过未决定的项目内容并给出警告。

## 扩展

### 技能、提示模板、上下文文件和 hooks

**技能**从以下位置加载：

- 主目录和已信任项目中的 `.agents/skills` 与 `.claude/skills`；
- profile 的 `skills/`。

这些根目录默认被发现；`[skills] disabled` 可排除指定名称的技能。用 `chui skills list` 列出技能，或在界面中用
`/skills` 选择。`AGENTS.md` 和其他上下文文件见
[modules/context-files](modules/context-files/README.md)。

**提示模板**是放在 profile 的 `prompts/` 以及已信任项目 `.agents/prompts` 和 `.claude/commands` 中的 Markdown 模板。每个文件注册为同名命令；`/name text` 会把正文中的 `$ARGUMENTS` 替换后作为用户消息发送。见 [modules/prompts](modules/prompts/README.md)。

**Hooks：** `chui hooks list` 列出，`chui hooks trust` 批准命令 hooks。桌面客户端只编辑 `hooks.json` 文件；保存在其中的处理器即视为已批准，之前已批准的处理器也保持批准状态。带 `args` 的处理器直接用这些参数执行 `command`，不经过 `$SHELL -lc`。设置 `"onFailure": "block"` 后，`PreToolUse`、`UserPromptSubmit` 或 `PermissionRequest` 处理器启动失败、超时、非零退出或输出非法时按阻断或拒绝处理；`Stop` 与 `PreCompact` 处理器出错从不阻断。

### MCP

MCP 支持 stdio 和 Streamable HTTP 服务器：工具、资源和 elicitation，全部经过权限闸门。

```toml
[mcp_servers.local]
command = "/path/to/server"
args = []
env_vars = ["SERVICE_TOKEN"]     # 透传；除 HOME、PATH 等少数基础变量外不传其他变量

[mcp_servers.remote]
url = "https://mcp.example/mcp"
tool_timeout_sec = 60
```

```sh
chui mcp list
chui mcp login remote [--scopes a,b] [--no-browser]   # 浏览器 OAuth（PKCE 本地回调，远端可用 --no-browser 手动粘贴）
chui mcp logout remote
```

OAuth 令牌自动刷新，以 0600 权限保存。登出会删除本地令牌，但不会在服务器上吊销。
静态 header 或 `bearer_token_env_var` 优先于 OAuth。对 `chui app-server` 托管的外部 Runtime，Tiechui 会额外启动绑定当前会话的内部本地 MCP 网关，但仍不提供对外开放的 `chui mcp serve`。见 [modules/mcp](modules/mcp/README.md)。

## 会话与诊断

- **会话。** 追加写入的 JSONL 树，带分支。
  - 恢复会话会还原消息和模块状态。
  - 不会还原会话授权或旁聊。
  - 恢复选择器支持搜索和预览。见 [crates/tiechui-session](crates/tiechui-session/README.md)。
- **`chui doctor`。** 只读，发现问题时以非零状态退出。它检查：
  - 已安装的二进制是否与所有权记录一致；
  - 中断的安装；
  - 0700 的 profile 目录，0600 的密钥和令牌文件，以及含内联密钥的 `providers.toml`；
  - 配置和授权的结构，以及会话版本。

  它从不打开密钥或令牌文件，也从不打印凭据。用 `--prefix` 和 `--profile` 指向别处。
  从源码构建的二进制会跳过安装检查。
- **`chui home relocate`。** 移动 `$TIECHUI_HOME` 目录后，运行
  `chui home relocate --from 旧目录 [--profile 新目录] [--json]` 原子改写会话头、编码会话目录、Worktree 登记表、Bot 群聊日志与回退清单中的绝对路径，同时保持原有文件权限。

## 开发

你需要：

- Rust 1.95.0、Git、Python 3.10+（仅标准库）、Node 25（可选）；
- `just`、`cargo-nextest`、`cargo-deny`、`lizard` 1.26.2（或执行一次 `uvx lizard@1.26.2 --version` 留下缓存）；
- `rg`，用于内容搜索测试。

测试不联网，也不使用真实凭据。

```sh
cargo fetch --locked && cargo deny fetch    # 离线检查前执行一次
just check     # fmt、clippy、圈复杂度、nextest、deny、schema 与 TypeScript 漂移、打包测试
just pty       # 针对本地模拟 provider 的终端模拟器测试
just pty resume approval                    # 选定的 PTY 用例
just session-model                          # 种子驱动的 app-server 会话生命周期模型检查（默认 10000 组）
```

- `check` 的每一部分都是独立 recipe：`fmt`、`lint`、`complexity`、`test`、`deny`、
  `schema-check`、`ts-check` 和 `packaging-check`。
- `just complexity` 拒绝圈复杂度超过 9 的函数，已登记在 `scripts/complexity-baseline.json` 的除外。
  函数变简单或搬走后，执行 `python3 -B scripts/complexity.py --update` 收紧清单。
- `just fmt` 只检查；`cargo fmt --all` 会改写。
- 磁盘较小时设置 `CARGO_INCREMENTAL=0`。
- PTY 测试见 [tests/pty](tests/pty/README.md)。

**CI**（`.github/workflows/ci.yml`）在 Linux 和 macOS 上以 `NEXTEST_PROFILE=ci` 运行
`just check`，并运行 `just pty --retries 1`；在 Windows 上以 `--all-features` 构建整个工作区，
并运行完整工作区 nextest 测试套件（`--profile ci`）与文档测试。

**发布**（`.github/workflows/release.yml`）由与 workspace 版本一致的 `v*` tag 触发：

- 在原生 Linux x86_64 与 aarch64、macOS arm64 与 x86_64 runner 上构建 tarball，并为 Windows x86_64 构建 zip；
- 把它们和合并的 `SHA256SUMS` 附加到**草稿** release，由你手动发布；
- 带注释 tag 的说明（`git tag -a v0.7.0 -F notes.md`）就是 release 说明；
- 发布 release 后，`.github/workflows/npm.yml` 发布 `@tiechui/cli`。

### 目录结构

| 路径 | 作用 |
| --- | --- |
| `crates/tiechui-protocol`、`tiechui-model` | 协议事件、app-server 契约与模型类型（[说明](crates/tiechui-protocol/README.md)） |
| `crates/tiechui-core` | 会话 actor：回合、工具调度、队列、重试、重放、模块生命周期（[说明](crates/tiechui-core/README.md)） |
| `crates/tiechui-providers` | Anthropic、OpenAI 兼容与 Google Gemini 协议（[说明](crates/tiechui-providers/README.md)） |
| `crates/tiechui-config`、`tiechui-session` | 类型化配置、JSONL 会话存储（[说明](crates/tiechui-session/README.md)） |
| `crates/tiechui-runtime` | 外部 Agent Runtime 驱动（`codex`、`claude`、`agy` ACP）、交接、分叉与回退（[说明](crates/tiechui-runtime/README.md)） |
| `crates/tiechui-workspace` | 工作区文件、Git 操作与提交图、终端、受管 Worktree、Bot、Bot 群聊与统一任务（[说明](crates/tiechui-workspace/README.md)） |
| `crates/tiechui-exec`、`tiechui-tools` | 进程执行、内置工具 |
| `crates/tiechui-tui`、`tiechui-cli` | 终端界面（只依赖协议，[说明](crates/tiechui-tui/README.md)）、CLI 与 `app-server`（[说明](crates/tiechui-cli/README.md)） |
| `crates/tiechui-module-api` | 模块 API |
| `modules/` | editing、exec、permissions、ask、hooks、context-files、skills、prompts、mcp、context、rewind、btw、goal、loop、compaction、subagents、tool-search、ptc |
| `xtask/`、`scripts/`、`tests/` | 维护任务、Schema/TypeScript 生成器、打包、PTY 测试 |

功能都以模块形式放在 `tiechui-module-api` 之后。内核不携带功能策略，也不包含外部 Runtime 知识，TUI 只依赖协议。
会话 actor 见 [crates/tiechui-core](crates/tiechui-core/README.md)。

## 状态

Tiechui 还很年轻，变化很快；1.0 之前配置和会话格式仍可能改变。尚不支持：

- 操作系统沙箱；
- 订阅登录；
- `chui mcp serve`；
- Homebrew。

## 许可证

Tiechui 采用 [GNU Affero 通用公共许可证 v3.0](LICENSE)。欢迎贡献，见
[CONTRIBUTING.md](CONTRIBUTING.md)。
