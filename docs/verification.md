# Nous 运行时与桌面端验证

在项目根目录打开 PowerShell。测试请使用独立的资料目录，避免写入日常会话。

```powershell
. .\scripts\toolchain.ps1
$env:NOUS_HOME = Join-Path $env:TEMP ("nous-tests-" + [guid]::NewGuid())
cargo fmt --all -- --check
cargo test --locked --no-fail-fast
```

## M0 运行基线

使用 Python 3.11 或更高版本和调试版 CLI。两个 Python 脚本会启动真实 Host，每次建立独立的临时资料目录。模型请求发往本机回环地址上的模拟服务，无需模型账号。在依赖已经缓存的环境中，可给 Cargo 命令加上 `--offline`。

在项目根目录运行以下 PowerShell 命令。脚本会把每轮测量单独保存在已忽略的 `test-results` 下。任一命令失败就停止，保留失败记录，修复后重新运行。

```powershell
cargo build --locked --bin nous
if ($LASTEXITCODE) { throw "CLI build failed" }
cargo test --locked --lib --test host --test sync_cost --test remote_host --no-fail-fast -- --test-threads=4
if ($LASTEXITCODE) { throw "Runtime tests failed" }
cargo test --locked --test sync_cost -- --ignored --nocapture
if ($LASTEXITCODE) { throw "Synthetic benchmark failed" }
$target = (cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json).target_directory
$cli = Join-Path $target 'debug/nous.exe'
$out = New-Item -ItemType Directory -Path ("test-results/m0-" + [guid]::NewGuid()) -Force
foreach ($round in 1..3) {
    foreach ($test in 'context_baseline', 'sync_relay') {
        python -u "tests/$test.py" $cli --output (Join-Path $out "$test-$round.json")
        if ($LASTEXITCODE) { throw "$test failed in round $round" }
    }
}
$out.FullName
```

在 Linux 使用相同的 Cargo 测试命令。构建后将下面的 CLI 路径指向实际的目标目录，临时目录应足够短，以容纳 Unix socket 的路径。

```sh
set -e
out=$(mktemp -d)
cli="${CARGO_TARGET_DIR:-target}/debug/nous"
for round in 1 2 3; do
  for test in context_baseline sync_relay; do
    python3 -u "tests/$test.py" "$cli" --output "$out/$test-$round.json"
  done
done
echo "$out"
```

### 检查上下文和恢复

每组连续读取同一份 4 KiB 文件 10 次。变更组在第 6 次读取前等长改写。检查每轮发给模型的工具结果、历史引用指向和日志中的全部 10 份原文。下表记录 0.1.0 的预期行为。后续改造要保留旧路径的对照数据。

| 会话 | 文件 | 第 11 次请求中的正文 | 引用 | 本机样本增长量 |
| --- | --- | --- | ---: | ---: |
| 项目 | 不变 | 10 份原版 | 0 | 43,012 B |
| 项目 | 改写 | 5 份原版、5 份新版 | 0 | 43,012 B |
| 主个人 | 不变 | 1 份原版 | 9 | 6,597 B |
| 主个人 | 改写 | 1 份原版、1 份新版 | 8 | 10,647 B |

`growth_bytes` 是末次 HTTP 请求正文长度减去首次长度。路径和平台可影响绝对值。按同一会话类型、同一输入比较，避免将字节数换算成计费 Token。结构与内容需要严格匹配，字节数用来观察变化。

不变组还会从根节点分叉并改写文件。关闭 Host 后使用原目录重新启动，核对活动分支、跳回原路径、检查磁盘上的新版仍然存在。项目会话重新读文件应得到新版。主个人会话可回读当前路径的旧证据，但跨分支和重置后的回读必须被拒绝。

### 检查工具、预算和中断恢复

使用临时资料目录、测试项目及回环模型服务。测试只对自身创建的会话日志模拟回执损坏。运行前把构建目录换成本机实际路径。

```sh
cargo test --offline --locked --lib --test host
cargo build --offline --locked --bin nous
python tests/harness_m2.py target/debug/nous
python tests/harness_m25.py target/debug/nous
```

Windows 将两个脚本的程序路径改为 `target/debug/nous.exe`。安装有其他版本时，使用本次构建的绝对路径，避免调用日常 Host。

- R02 和 R09 覆盖拒绝、取消、迟到答复、重载撤权、扩展参数及命令变化，并确认真实写入和 Shell 对照能够生效。
- R05 用回环请求计数核对子任务和父任务的共同上限。超额后下一条输入仍在队列，人工恢复后只消费一次。
- 用 `harness_m25.py` 复查 R05 并发计时。设置 1,500 毫秒额度，父任务等待提问或审批，子任务延迟到期后才返回。确认没有额外模型请求，迟到回复被拒绝，关闭诊断仍然生效。双子任务全部结束后再等待 1,750 毫秒应能继续。用 `--case question` 可单独复现旧版问题。
- 同一脚本的 `allow`、`more`、`missing` 分别覆盖最终答案超额、超额后还要请求和供应商未返回用量。审批时有请求未结算，余额应未知。结算后从 30/36 变为 40/36，分别提示剩余 6 和超出 4。工具通知不得插入审批与答复之间。
- R03 和 R08 在一次性工作区分别检查强制终止、实际写入后回执缺失、外部改动、并发创建、关闭统计以及重启后人工核对。测试结束后不应出现重复写入。
- 按轮查询结果应与全量查询对应项相同，错误的定位信息应触发回退。再运行 `harness_m1.py`、`context_baseline.py` 和 `sync_relay.py` 检查既有功能。

### 检查执行器协议、进程退出和交接

使用临时资料目录、回环服务和 Rust 编译的协议样本，无需账号。以下命令从项目根目录运行，测试进程需要能找到 `rustc`。

```sh
cargo test --offline --locked --lib engine::runtime
cargo test --offline --locked --test host runtime_contract
cargo test --offline --locked --lib handoff_does_not_promote
```

- R06 让 Codex 在启动回复前先发审批、文本及结束事件，Claude Code 在初始化完成前先发控制请求。拒绝后应只收到一次审批，结果严格为 `early-late`。另外测试 Pi 扩展交互、过期回复、跨轮输出、分片、超大帧和队列溢出。
- 对照同线程旧轮次、缺少轮次、启动回复等待审批、当前轮次四种场景。仅确认匹配的当前轮次可收到一次允许。检查临时目录中的授权标记。
- 让模拟执行器写入一个字节并保持静默。手动停止后重启 Host，未核对前不能恢复队列。另设 1 秒静默时限，延迟 1.3 秒回答审批仍能完成，静默写入则须超时并记录 `unknown`。
- 用通道阻塞安装路径读取，直到调用方已经超时才释放。确认迟到结果不会恢复旧模型列表。
- 探测期间模拟版本检查完成，检查新目录和最新版本号同时保留。更换安装路径时应拒绝旧结果。Windows 同时放置两种 npm 目录，旧版应可手选并保留现有路径优先级。
- 刻意阻塞 Claude Code 的探测，确认 Pi 和 Codex 已发布新版本。普通同步不携带详细矩阵，主动发现结束后返回完整信息。
- 让原生执行器启动保持回环连接的子进程，停止会话后连接应关闭。Windows 另测强杀临时 Host 后连接关闭。Linux 和 macOS 仍需实机验证强杀后的清理。
- Windows 另运行 `cargo test --offline --locked --lib host_exit_during_suspended_launch`。在挂起进程尚未加入任务作业时终止父进程，验证该挂起进程在 3 秒内退出。
- R10 让 Cell 读取文件，执行失败命令，转交 Pi，模拟丢失原生会话，再切回 Cell。新请求读到外部修改后的内容，旧附件不可再读。跳回旧分支后不应出现被截断的结果。手动核对和旧记录缺失回执不能被当成成功。
- 准备编辑后，把文件改名并用相同内容新建同名文件。旧编辑应被拒绝。历史末尾追加多条长输出后，交接仍应包含首个目标和最近的用户要求，截短的消息仍能逐行解析。

本机装有 Codex 或 Claude Code 时，可另用 `python tests/native_loopback.py target/debug/nous --codex CODEX_EXE --claude CLAUDE_EXE` 验证真实进程。参数填写可信的可执行文件路径，可重复传入多个版本或只测试一种。脚本使用临时配置和本地模拟模型服务，核对协议握手、仅一次模型请求、文本和结束回执。该检查不覆盖生产账号、计费和真实权限弹窗。

### 检查同步

`sync_relay.py` 为每个 128 字节的 ASCII 帧写入会话号和帧序号。1、4、8 个会话各运行一组。完整模式、增量模式、慢轮询、暂停后恢复和新连接必须逐字还原选中会话，不能串入其他会话的内容。

首次同步不计入 `wire_B`。比较每轮轮询次数相同的 `legacy` 与 `patch`，按各自累计的请求与响应字节求比例。将空闲开销单列。检查 `patches` 确认实际走过增量路径。重连时间包含新启动的中继进程，单机延迟仅作参考。详见[同步复测](sync-performance.md)。

## M1 运行记录与项目证据

在临时资料目录运行真实的 Host、CLI 和本机 SSE 模型替身。脚本使用独立项目和环境变量，只在回环地址监听。初次验证使用以下命令。若有本轮改动前构建并保留的可信 CLI，可在 Python 命令后追加 `--old <绝对路径>` 测试双向读取。省略时只验证禁用标记后的兼容路径。

```powershell
cargo build --locked --bin nous
if ($LASTEXITCODE) { throw "CLI build failed" }
$target = (cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json).target_directory
$cli = Join-Path $target 'debug/nous.exe'
$out = New-Item -ItemType Directory -Path ("test-results/m1-" + [guid]::NewGuid()) -Force
cargo test --locked --lib --test host -- --test-threads=4
if ($LASTEXITCODE) { throw "Runtime tests failed" }
foreach ($round in 1..3) {
    python -u tests/harness_m1.py $cli --output (Join-Path $out "project-$round.json")
    if ($LASTEXITCODE) { throw "M1 failed in round $round" }
}
python -u tests/context_baseline.py $cli --output (Join-Path $out 'baseline.json')
if ($LASTEXITCODE) { throw "Baseline failed" }
```

Linux 可使用 `python3 tests/harness_m1.py "${CARGO_TARGET_DIR:-target}/debug/nous"`。执行器测试会用 `rustc` 编译临时 Pi 协议替身。测试环境请保持运行诊断默认开启。

| 检查 | 预期 |
| --- | --- |
| R01 队列与追加 | 排队输入各启动一次，接受的追加归到同一轮。拒绝的追加只进入下一轮。模型目录未就绪时不消费队首，就绪后显式恢复。 |
| R04 证据 | 两组均有 10 次工具调用及 10 份历史原文。开启后，不变组为 1 份正文和 9 条引用，变更组为 2 份正文和 8 条引用。 |
| 回读边界 | 跨分支、非成功文本读取及主个人会话重置前的结果均不可回读。重启并跳回原分支可读。无工具的摘要请求使用有界原文，摘要后按可见内容重建引用。 |
| 重试与内容 | 首次请求返回 503，下一次成功。总计 8 次请求尝试、1 次重试、6 对工具调用与结果。两次改写后从实际发出的消息中取出最后一个随机值。 |
| 回退 | 同名扩展仍收到调用，关闭引用后恢复正文。无诊断数据的旧记录显示未知。`inspect` 不启动 Host，也不修补不完整的末行。 |

诊断通过 JSONL v2 的可选 `run` 字段记录，不改变原有事件枚举和 v4 请求。每个 Cell 请求单独记录正文、规则、工具定义、历史、证据、附件的逻辑大小及估算 Token。这些分项与序列化后的完整请求体采用不同口径，不能直接求和。`reserved_tokens` 表示已知模型窗口与规划输入预算之差，包含安全余量。外部执行器未上报的内部尝试数和未知的供应商用量显示为空。

## M4 可验证委派

### 从交付到验证

在个人会话委派工具 `send_message` 或 `start_session` 中，用 `message` 给执行者说明具体工作。在委派方用 `acceptance` 记录验收条件，用 `artifacts` 列出需要核对的相对文件路径。例如下面的请求会在独立检查通过后唤醒发起人。

```json
{
  "session": "<目标会话 ID>",
  "message": "修正 value.txt，内容应与 expected.txt 相同。保留 expected.txt。",
  "key": "repair-value-1",
  "acceptance": "两个文件内容一致",
  "artifacts": ["value.txt", "expected.txt"],
  "wake": "verified"
}
```

目标项目可用两个只读 Explorer 并行定位实现和测试。用 `wait_agent` 的 `all=true` 等待汇总，再给临时 Worker 配置 `write_paths=["value.txt"]`。指定清单的 Worker 只能用写入或编辑工具修改清单中的文件，不能运行 Shell。省略清单时沿用已有策略。临时子任务仍受父任务预算和运行时策略约束。

任务首次结束后运行 `nous tasks <源会话 ID>`。找到对应的任务 `id`、目标 `session`、交付节点、文件和验证状态。可在桌面任务卡查看验收条件、结果和已登记的命令节点。以下示例在 Windows 本机操作，先确认两个文件和检查命令均可信。

```powershell
$task = (nous tasks $owner | ConvertFrom-Json) | Where-Object id -eq $taskId
$target = $task.session
nous shell $target 'if (!(Test-Path value.txt) -or !(Test-Path expected.txt)) { exit 2 } if ((Get-Content -Raw value.txt) -cne (Get-Content -Raw expected.txt)) { exit 1 }'
nous watch $target
nous show $target --json
# 人工确认最新节点正是上述命令的 output 或 error，填入其 id。
nous verify-task $owner $taskId $outputNode
nous inspect $owner --json
```

跨 Host 时在目标 Host 运行 Shell、查看历史，在源 Host 登记验证。目标 Host 只提供退出码、节点、时间和内容摘要。操作员负责选择足以覆盖验收条件的命令。退出码 0 仅证明所选命令通过，验收文字不会自动执行。验证记录对应当时的快照。工作区后续变更不撤销历史记录，新的交付应使用新键。

- `delivery_status` 表示是否拿到交付。独立的 `verification_status` 为 `pending`、`passed`、`failed` 或 `unavailable`。旧记录、文件缺失或未声明范围时不会自动通过。文件范围为 1–32 个工作区普通文件，合计最多 32 MiB，不跟随链接。只核对声明文件。未声明文件、系统环境和测试质量需要人工判断。
- 验证必须在同一分支、交付之后、没有新工作插入的情况下进行。可连续重跑检查。检查前后和登记时都要匹配交付时的内容摘要。可用的 Git 分支、提交和工作区改动标志也要一致。检查可能生成未跟踪文件，请把测试缓存放在项目外或已忽略的目录。
- `checked` 在检查得出任一结论后唤醒，`verified` 只在通过后唤醒。二者都需要声明文件。每个订阅只唤醒一次。`done`、`success`、`failure`、`all` 仍基于执行状态。同组执行结束后汇总使用 `wake="all"` 和同一 `group`。
- 丢失确认时，同一键和内容只查原回执。无法确定是否收件时保持未知或离线。检查目标会话和实际文件后再决定是否新建任务。不要自动换键重发。
- 在 `[harness]` 中设置 `task_verification=false` 并重载，可停止登记新验证和验证唤醒。保留历史结果。旧版本不识别此配置项，降级前移除它。升级和降级前先停止 Host 并备份资料目录。

### 本地回归

以下命令使用两个可信的本地 CLI。先把 `$previous` 设为升级前的可执行文件路径，把 `$current` 设为当前路径。测试在独立临时目录运行，使用 Python 3.10 以上版本和 rustc。故障代理默认替换测试进程的 SSH 客户端。加 `--openssh` 会使用系统 OpenSSH 客户端、可选的 AsyncSSH 和一次性密钥，只监听本机回环地址。

```powershell
python tests/harness_m4.py $current --old $previous --output m4-checks.json
python tests/harness_m4.py $current --openssh --output m4-ssh.json
python tests/sync_relay.py $current --stress --output m4-sync.json
python tests/harness_eval.py $previous $current --output m4-evaluation.json
```

评测使用固定响应、固定文件快照和独立校验。报告统计全部任务，包含失败项。原生请求与 Cell 请求分别计数，字节仅统计 Cell 请求体。未报告的 Token 保持未知。单轮结果只用于回归判断。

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

## M0.1 Windows 更新交接

使用真实更新助手和临时目录内的模拟桌面程序。测试不会覆盖已安装的 Nous。安装失败场景使用对安装参数返回非零状态的 Windows 系统程序，不能替代真实安装包的重装测试。

```powershell
foreach ($round in 1..10) {
    cargo test --locked --test desktop_update -- --test-threads=1 --nocapture
    if ($LASTEXITCODE) { throw "Windows handoff failed in round $round" }
}
```

每轮检查下列七种场景。每个场景保留 20 秒上限，分别检查交接前后的 CLI 内容、锁的归属及释放。只统计外层测试结果，模拟桌面程序还会输出自己的测试摘要。

| 场景 | 验收条件 |
| --- | --- |
| `locked` | Host 写锁被占用时，助手不能完成预留，日志记录锁等待失败。 |
| `abandon` | 测试在助手等待桌面退出时提前结束，回收该测试启动的助手，写锁可重新获取。 |
| `cancel` | 没有提交标记时取消更新，原程序不变。 |
| `setup` | 安装程序失败，记录安装和重启进程信息，原桌面带错误信息重启。 |
| `early-exit` | 模拟桌面以 42 退出。助手记录退出码并返回 1，测试能直接识别失败路径。 |
| `rollback` | 无法启动替换后的桌面程序时恢复原文件，再启动原程序。 |
| `retry` | 前面失败后可以重新更新，CLI 替换成功，重启不携带旧的错误信息。 |

自动化测试显式传入助手参数 `--no-dialog`，关闭提交后的错误提示框，并使用 `CREATE_NO_WINDOW` 启动模拟安装程序和模拟桌面，避免测试依赖单独的控制台窗口。正常桌面更新不传该选项。两条路径遇到助手错误都会保留失败日志并返回非零状态。判断安装和重启是否成功时，分别查看 `setup.exit` 和 `restart.exit`。助手返回 0 也可能表示安装失败后成功启动了旧版本。

复测中曾观察到 `restart.exit -1073741510`，对应 Windows 的 `0xC000013A`（`STATUS_CONTROL_C_EXIT`）。该状态表明模拟桌面因控制台控制事件退出，不能据此确定事件由谁触发。真实桌面程序使用 Windows GUI 子系统，模拟程序是控制台测试二进制。

失败时测试输出场景名和最近最多 20 条更新事件。按助手的 `pid` 和相对耗时 `ms` 定位，结合 `setup.spawn`、`restart.spawn` 追踪子进程。遇到 `helper.no_dialog` 表示测试已记录失败并跳过弹窗。临时目录在测试结束时清理，复查时请保存本轮测试输出。

交接结束后，测试重新获取 `daemon.lock`，若 `exit.lock` 尚在则一并验证。清理该轮临时目录遇到 Windows 错误码 5、32、33 或 145 时，每隔 100 毫秒重试，最多等待 5 秒。恢复后报告重试次数，持续占用则测试失败。这个等待只用于清理测试文件，不能延长交接的 20 秒上限。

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
