<p align="center"><img src="assets/nous.png" width="76" height="76" alt="Nous"></p>

<h1 align="center">Nous</h1>

<p align="center">一个个人智能体，管理本机和 SSH 远程主机上的项目。</p>

<p align="center">
  <strong><a href="https://github.com/old-zhuo/Nous/releases/download/v0.1.0/nous-windows-x64-setup.exe">下载 Windows 安装版</a></strong>
  &nbsp; · &nbsp; <a href="https://github.com/old-zhuo/Nous/releases/download/v0.1.0/nous-windows-x64.zip">便携 ZIP</a>
  &nbsp; · &nbsp; <a href="docs/build.md#linux">Linux</a>
  &nbsp; · &nbsp; <a href="docs/build.md#macos">macOS</a>
  &nbsp; · &nbsp; <a href="#快速开始">快速开始</a>
  &nbsp; · &nbsp; <a href="docs/guide.zh.md">中文使用指南</a>
</p>

通过桌面端或命令行告诉 Nous 你想完成什么。它可以使用内置编程智能体 **Cell**，也能把任务交给已安装的 **Codex、Claude Code 或 Pi**。你可以打开项目会话检查命令、代码和执行结果，然后回到原对话继续讨论。

> 我刚接手订单服务。请找出导出日期格式在哪个类里设置，并列出相关单测和运行命令。先只读检查，给我文件路径和依据，不要改代码或启动服务。

**[Nous 的运行机制](docs/runtime.md)**　Host 管理会话、任务队列和工具权限。Cell 负责内置的模型调用与工具执行。选择外部智能体时，Nous 通过对应协议传递任务、记录进度，并在你重新连接时恢复会话视图。

## 下载与系统支持

| 系统 | Nous 0.1.0 获取方式 |
| --- | --- |
| Windows x64 | [安装版](https://github.com/old-zhuo/Nous/releases/download/v0.1.0/nous-windows-x64-setup.exe) 或 [便携 ZIP](https://github.com/old-zhuo/Nous/releases/download/v0.1.0/nous-windows-x64.zip)，均包含桌面端、CLI 和 Host。已在 Windows 11 x64 验证。 |
| Linux | [从源码构建](docs/build.md#linux)，包括 x86_64 桌面端以及 x86_64、ARM64 的 Host 和 CLI。 |
| macOS | 在 Apple 芯片 Mac 上[从源码构建](docs/build.md#macos)。 |

[版本说明](https://github.com/old-zhuo/Nous/releases/tag/v0.1.0) · [SHA-256 校验值](https://github.com/old-zhuo/Nous/releases/download/v0.1.0/SHA256SUMS) · [English](README.md)

## 从源码启动

在项目根目录使用稳定版 Rust 构建 CLI、Host 和桌面应用。各平台的工具链要求见[构建说明](docs/build.md)。

```sh
cargo build --locked --bins
cargo run --locked --bin nous-desktop
```

默认数据目录为 `~/.nous`。设置 `NOUS_HOME` 可以指定独立的绝对路径。通过 SSH 部署时，可设置 `NOUS_HOST_DIR` 或指定远程 CLI 路径。

## 可以用 Nous 做什么

| 你想完成的工作 | Nous 怎么帮你 |
| --- | --- |
| 接手一个项目 | 在个人对话里给出项目和目标，委派给编程智能体，在右栏「活动」跟踪进度 |
| 修复问题并验证 | 在项目会话读取代码、修改文件、运行测试，展开工作记录核对实际输出 |
| 同时排查实现和测试 | 让 Cell 派两个只读 `explorer` 分头查找。展开任务组看工具记录，单独停止某项或按 Esc 返回原草稿。子智能体设置 · [角色与权限](docs/runtime.md#子智能体设置sub-agents) |
| 中途离开工作台 | 桌面在后台保存草稿，正常关闭时写入待保存内容。侧栏区分执行中和等待回答的会话。 |
| 检查本地改动 | 打开右侧[文件和 Git 面板](docs/guide.zh.md#本地项目右侧边栏)，定位文件、浏览提交历史、暂存改动。提交前核对仓库里所有已暂存的文件。 |
| 尝试另一种实现 | 按 `Ctrl+T` 打开对话树，预览节点、从历史消息分叉或编辑并重新发送 |
| 处理截图和附件 | 把截图或文档放进输入框，检查图片缩略图，在支持视觉的模型中分析截图 |
| 跟踪长任务 | Host 在项目所在机器执行工作，关掉窗口后可从 CLI 或重新连接的桌面查看同一会话 |
| 复用工作经验 | 在个人对话中检索历史、维护长期记忆，按项目加载技能和规则，查看上下文与用量 |
| 调整工作台 | 设置快捷键、[切换主题](docs/themes.md)、修改头像和界面语言 |

## 快速开始

1. **打开 Nous。** Windows 运行安装程序后从开始菜单打开。便携版请完整解压，双击根目录的 `Nous.exe`，保留 `bin\nous.exe`。无需安装 Rust、Node.js 或编译器。
2. **连接模型。** 在「设置 → 模型中心 → 渠道与模型 → 连接供应商」填写本机渠道信息。只在设置内输入凭据。若已使用外部执行器，在「设置 → Agent 管理」检查对应主机上的安装。
3. **提出第一个任务。** 在个人对话发送上方示例。项目重名时补充主机和绝对路径，核对目录访问请求。也可打开项目并点旁边的 **+** 开始独立会话。
4. **检查依据。** 展开委派事件，查看实际读取的文件、命令输出和变更。点击左栏的 Nous 头像卡片返回个人对话。
5. **验证交付。** 需要独立验收时，先声明交付文件，再由操作员执行可信检查并登记结果。任务卡会分别显示执行和验证状态。参见[可验证委派](docs/verification.md#m4-可验证委派)。

> 请只在可信的仓库和主机工作。智能体与扩展可能直接以当前账户权限操作文件、运行命令。“只读”是给智能体的指令，强制隔离需要由操作系统提供。切换对话分支不会还原磁盘文件。

## 模型与账号

- **Cell** 支持 DeepSeek、OpenAI Responses、Anthropic Messages 和兼容 Chat Completions 的服务，也能连接本地服务。提供 OpenRouter 和 OpenCode Go 预设。[配置示例](config.example.toml)
- **外部执行器**使用目标主机已有的 Codex、Claude Code 或 Pi 及其账号。个人对话和项目任务可以选用不同的模型与执行器。
- **账号与费用**由供应商决定。OpenAI 登录为实验能力，订阅权益与 API 用量分开。各台 Host 独立配置凭据。切换供应商时，已有上下文可能被发往新服务。

## CLI

Windows 安装时可选加入 PATH，便携版请在解压目录将下列 `nous` 换成 `.\bin\nous.exe`。Linux 和 macOS 从源码构建后使用 `./target/release/nous`。以下自检不调用模型。在可信的项目目录运行，用 `new` 打印的会话 ID 替换 `SESSION_ID`。

```sh
nous --version
nous new .
nous shell SESSION_ID "echo hello"
nous watch SESSION_ID
```

配置好模型后，还可以从终端委派、查看项目会话和导出记录。

```sh
nous models --json
nous run --personal "请根据订单服务的 README 解释测试流程，只读取文件。"
nous ls
nous show SESSION_ID --json
nous tree SESSION_ID
nous export SESSION_ID > transcript.md
```

## SSH

先用 `ssh -T -oBatchMode=yes devbox echo ok` 验证可信 SSH 别名。在「设置 → 主机与连接」添加主机。受管部署使用与桌面端匹配的 CLI。也可将对应架构的 CLI 放到目标机，在主机配置里填写 `binary` 路径并自行维护版本。不会自动复制项目仓库或本机模型凭据。[远程主机指南](docs/guide.zh.md#远程主机)

0.1.0 仅提供 Windows 成品。连接 Linux 主机时，请先在目标机器[构建同版本 CLI](docs/build.md#linux)，再将 `binary` 设为该程序的绝对路径。

```sh
nous -H devbox ls
nous -H devbox remote --json
```

## 数据与隐私

配置和会话默认放在项目 Host 的 `~/.nous`，可通过 `NOUS_HOME` 单独指定。个人资料位于本机 `personal/` 下。关闭窗口后后台任务仍可能运行并计费。主机退出后，未完成工作可能中断。升级前请确认没有活动任务。

对话、命令输出和文件片段可能以明文保存在主机。模型、搜索、网页抓取和远程图片功能可能向外部服务发送内容。启用前请核对提供商、项目范围和敏感信息。

## 文档

[使用指南](docs/guide.zh.md) · [运行机制](docs/runtime.md) · [记忆](docs/recollection.md) · [技能与扩展](docs/extensions.md) · [架构](docs/architecture.md) · [开发与构建](docs/build.md) · [验证范围](docs/verification.md)

[Apache License 2.0](LICENSE)
