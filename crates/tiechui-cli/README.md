# tiechui-cli

The `chui` and `tiechui` command-line entry points share a current-thread Tokio
runtime. See the [root README](../../README.md) for configuration and usage.

## GitHub

`chui app-server` 在执行主机上调用 `PATH` 中的 `gh`。`git/pr` 返回当前分支
的 PR 状态。`git/pr_details` 接受 `root`、`repo`（`owner/repo`）和 `number`，
按编号读取详情。缺失的统计和查询错误以不同的状态返回，客户端不接收
`gh` 的错误原文。协议类型见 [app-server.ts](../../schema/app-server.ts)。

## Windows MSVC stack

`build.rs` reserves 8 MiB for each CLI binary's main-thread stack with
`/STACK:8388608`. It checks Cargo's target configuration, not the build host, and
emits a binary-only linker argument. Libraries, integration-test executables,
Windows GNU and Unix targets do not receive this setting. The linker retains its
default initial stack commit size.

This provides headroom for polling nested session futures on the main thread;
large search buffers remain heap-allocated. The CLI regression test reads the PE
headers of both binaries to verify their stack reserve.
