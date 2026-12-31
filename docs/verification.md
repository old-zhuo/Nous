# Nous 桌面端验证

在项目根目录打开 PowerShell。测试请使用独立的资料目录，避免写入日常会话。

```powershell
. .\scripts\toolchain.ps1
$env:NOUS_HOME = Join-Path $env:TEMP ("nous-tests-" + [guid]::NewGuid())
cargo fmt --all -- --check
cargo test --locked --no-fail-fast
```

## 文档样式

`cargo test --locked --test word_layout` 用程序生成的模板验证样式覆盖、编号、分节、表格、文本框、分页和循环引用保护。要在本机验证额外的文档，可在 PowerShell 中运行以下命令。该用例要求文档具有字号和页面尺寸，输出为计数。请将私人文件放在仓库之外。

```powershell
$env:NOUS_WORD_SAMPLE = 'C:\Documents\template.docx'
cargo test --locked --test word_layout local_word_layout_counters -- --ignored --nocapture
Remove-Item Env:NOUS_WORD_SAMPLE
```

## 窗口和主题

在已登录的图形桌面中依次运行窗口测试。运行时不要切换窗口或输入文字。

```powershell
cargo test --locked --bin nous-desktop native_windows_keep -- --ignored --test-threads=1
cargo test --locked --bin nous-desktop native_scroll_into_long_answer -- --ignored --test-threads=1
```

1. 启动桌面端，检查主界面的薄荷气泡、标题和中文输入。
2. 打开外观设置，预览深色主题，按 Esc 确认恢复之前的配色。
3. 在快捷键面板检查按键提示。回到对话，滚动长回复，确认焦点和选区保持正常。

## 子智能体和草稿

使用本机回环模型测试临时任务，覆盖并发、取消、失败隔离、重启、角色权限和结果回传。请在独立的 `NOUS_HOME` 下运行。

```powershell
cargo test --locked --test host temporary_agents
cargo test --locked --lib observation
cargo test --locked --bin nous-desktop drafts
```

手动检查「设置 → 子智能体」中目标主机、并行上限和模型选择。用临时项目新建草稿，输入文本但不发送，关闭后重新打开窗口，检查草稿是否恢复。真实账号、远程 SSH 和付费模型需另行验证。

## Windows 分发包

按[开发文档](build.md)生成安装程序和便携包，检查 `target/dist` 内的安装程序、便携包和校验清单。解压便携包，运行 `.\bin\nous.exe --version`，再打开同一目录下的 `Nous.exe`。

## 公网访问测试

在 GitHub Actions 中手动运行 Nous checks，勾选公网检查选项，可在 Linux 运行器上请求 `https://example.org/` 并验证页面正文。此项需要公开 DNS 解析结果。如果本地代理将域名映射到保留地址，网络客户端会拒绝请求。

## Host 切换测试

使用 Python 3.11 或更新版本运行 `tests/baseline.py`。脚本在临时目录中复制构建输入，给当前包加上 `-rc.1` 后缀，按锁文件编译测试用 CLI。测试比较同一份源码的两个版本，覆盖任务占用、暂停队列、并发启动和失败恢复。它无法验证其他代码版本的数据兼容性。

Linux x86-64 上以普通用户运行。需要 Bash、jq、OpenSSH 服务端和客户端。SSH 用例只监听回环地址，生成临时密钥，使用自己的配置和独立资料目录。

```sh
cargo build --locked --no-default-features --bin nous
candidate=$(python3 tests/baseline.py "$(mktemp -d)")
NOUS_BASELINE_BIN="$candidate" cargo test --locked --no-default-features --test remote_host
bash tests/host_lifecycle.sh target/debug/nous "$candidate"
bash tests/ssh_loopback.sh "$candidate" target/debug/nous
```

Windows x64 上复测受管 Host 切换。

```powershell
$env:NOUS_BASELINE_BIN = python tests/baseline.py (Join-Path $env:TEMP ("nous-baseline-" + [guid]::NewGuid()))
cargo test --locked --no-default-features --test remote_host
Remove-Item Env:NOUS_BASELINE_BIN
```

Windows 安装包测试在一次性运行器上创建离线会话，重装后核对历史、程序版本、快捷方式和 PATH。Linux 在对应架构的运行器上验证 CLI。
