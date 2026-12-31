# Nous 0.1.0

桌面工作台、CLI 和 Host 共用一套配置。可在本机创建会话、执行命令、查看文件和管理任务，也可通过 SSH 连接远程主机。

## 本地构建

```sh
cargo build --locked --release --bins
```

命令行程序为 `nous`，桌面程序为 `nous-desktop`。Windows 下两个程序均带有 `.exe` 扩展名。运行时请将它们放在同一目录。

默认配置与会话保存在 `~/.nous`。本地构建未配置在线发布地址。

[快速开始](README.zh.md#快速开始) · [构建与打包](docs/build.md) · [验证方法](docs/verification.md)
