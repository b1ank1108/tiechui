# tiechui-cli

The `chui` and `tiechui` command-line entry points share a current-thread Tokio
runtime. See the [root README](../../README.md) for configuration and usage.

## 外部会话选项

`chui app-server` 在 `runtimes/list` 中用 `capabilities.runtime_options` 标明驱动
是否支持调整执行选项。打开会话后从当前模型的 `runtime_options` 读取可选值。
例如用 `session/submit` 提交 `{"kind":"set_runtime_options","options":{"effort":"high"}}`
只更新执行模式。等 `session_updated` 确认当前值，拒绝原因由 `error` 返回。
Bot 的外部默认值同样使用 `runtime_options`，工作树派发接受 `--effort` 和
`--service-tier`。原生会话使用 `thinking` 与 `set_thinking`。

## 会话输入队列

`session/submit` 通过 `move_queued`、`edit_queued`、`delete_queued` 和
`send_queued_now` 操作 `message_id`，通过 `set_queue_paused` 设置自动出队。
移动还要给出 `anchor_id`、`position` 和每次操作独有的 `operation_id`。
服务端确认队列操作后，可从 `session/snapshot` 读取更新后的 `queue_updated`。
收到 `-32012` 时按 `data.kind` 处理冲突，目标或锚点离队时刷新队列。

## Windows MSVC stack

`build.rs` reserves 8 MiB for each CLI binary's main-thread stack with
`/STACK:8388608`. It checks Cargo's target configuration, not the build host, and
emits a binary-only linker argument. Libraries, integration-test executables,
Windows GNU and Unix targets do not receive this setting. The linker retains its
default initial stack commit size.

This provides headroom for polling nested session futures on the main thread;
large search buffers remain heap-allocated. The CLI regression test reads the PE
headers of both binaries to verify their stack reserve.
