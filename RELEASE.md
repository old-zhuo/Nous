# Nous 0.1.0

One personal agent for your projects, on your own machine or over SSH.

[**Download for Windows**](https://github.com/old-zhuo/Nous/releases/download/v0.1.0/nous-windows-x64-setup.exe) · [Portable ZIP](https://github.com/old-zhuo/Nous/releases/download/v0.1.0/nous-windows-x64.zip) · [Quick start](https://github.com/old-zhuo/Nous/blob/v0.1.0/README.md#quick-start) · [中文使用指南](https://github.com/old-zhuo/Nous/blob/v0.1.0/docs/guide.zh.md)

## Windows x64

Both downloads include Desktop, CLI and Host. Run the installer or extract the entire ZIP, keep the `bin` directory alongside `Nous.exe`, and open `Nous.exe`. The Windows packages are unsigned. [Check the SHA-256 digests](https://github.com/old-zhuo/Nous/releases/download/v0.1.0/SHA256SUMS) before running them.

Windows x64 用户可选择安装版，或完整解压便携 ZIP 后双击 `Nous.exe`。请保留同目录下的 `bin\nous.exe`。两个版本都包含桌面端、CLI 和 Host，不需要安装 Rust。Windows 安装程序和应用未做代码签名。默认配置和会话保存在 `~/.nous`。

## 这个版本能做什么

- 在个人对话里分配本机与 SSH 项目任务，关闭桌面后可以重新连接查看进度。
- 使用内置 Cell，或接入已安装的 Codex、Claude Code、Pi。切换执行器时可查看交接摘要与仍需核对的事项。
- 为 Cell 配置工具权限、写入确认和预算。临时 Explorer 只读，Worker 可以限定可写文件。
- 查看每轮调用和工具记录。中断后，结果未确认的写入需要先核对，减少重复执行。
- 把任务交付与独立验证分开记录。可为交付文件登记检查命令的真实结果，并在验证通过后唤醒委派方。

## Linux and macOS

Source builds only for this release. See the [Linux build guide](https://github.com/old-zhuo/Nous/blob/v0.1.0/docs/build.md#linux) or the [macOS build guide for Apple silicon](https://github.com/old-zhuo/Nous/blob/v0.1.0/docs/build.md#macos).

本次仅提供 Windows x64 成品。使用 Linux 远端时请先在目标机器上构建同版本 CLI，并在 Host 配置中指定 `binary` 路径。
