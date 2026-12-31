# Host ↔ Desktop 同步复测

下列命令用于复测本地增量同步、重连和回退。请记录操作系统、Rust 版本与构建模式。协议、重置和队列边界见 [architecture.md](architecture.md#optional-live-sync-v1-v4)。不使用生产 profile、密钥或外网模型。

```sh
cargo test --locked --no-default-features --test sync_cost -- --include-ignored --nocapture --test-threads=1
cargo test --locked --no-default-features --test host live_cursor
cargo test --locked --bin nous-desktop link::tests
cargo build --locked --no-default-features
timeout 90 python3 -u tests/sync_relay.py target/debug/nous
```

## 自动化检查

Linux 持续集成使用本地 SSE 服务生成固定长度的文本，分别运行 1、4、8 个会话。每组检查完整快照、增量补丁、低频轮询和暂停恢复四个客户端，最后重建连接，要求正文完全一致。日志记录传输字节数和中继耗时。该用例没有调用外部模型，测量范围不包括图形渲染与远程网络延迟。
