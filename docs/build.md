# Nous 开发与构建

在项目根目录执行以下命令。

## 工程

使用稳定版 Rust（2024 edition）和项目锁文件。`nous-desktop` 是 GPUI 客户端，`nous` 是 CLI 和 Host。两者共享协议和配置。开发测试时给 `NOUS_HOME` 指定专用的绝对路径，避免切换正在工作的后台。本地构建默认关闭在线版本查询。

```sh
cargo fmt --all -- --check
cargo test --locked
cargo build --locked --release
cargo build --locked --release --no-default-features --bin nous
```

桌面验收见 [verification.md](verification.md)。进行图形测试时使用已登录的桌面会话。只需要 Host 时可关闭默认桌面特性。

### 本地桌面开发

仅修改 `src/desktop` 不会改变 Host 构建标识。修改共享源码、构建脚本、Cargo 清单、锁文件或配置模板后，重新构建配套的 CLI 和桌面端。可运行 `python scripts/bench-build.py --repeats 1` 在临时目录测量编译时间。脚本会复制未被忽略的新文件。

三种桌面渲染后端使用 [GPUI 本地补丁](../vendor/README.md)。从源码构建时请保留整个 `vendor` 目录。

## Windows x64

在 Visual Studio 的 x64 Native Tools 终端中准备稳定版 Rust MSVC、带 fxc 的 Windows SDK 和 Inno Setup 6。正常开发终端无需设置额外环境变量。可在已配置的开发终端运行，或者将 `NOUS_TOOLCHAIN` 指向本地工具目录。编译物默认放在 `target/release`，发行文件和校验清单位于 `target/dist/v<版本>`。

```powershell
. .\scripts\toolchain.ps1
$env:NOUS_HOME = Join-Path $env:TEMP ("nous-dev-" + [guid]::NewGuid())
cargo build --locked --release
.\scripts\package.ps1
```

安装版和便携版都使用 `Nous.exe` 加 `bin\nous.exe`。不要将这两个文件展平放入同一目录。Windows 下文件名不区分大小写，两者职责不同。配置新设备时，完整保留解压后的目录结构。

## Linux Host、Linux 桌面和 macOS

- 在 Windows 一并构建两个 Linux Host 时，使用 PowerShell 7.4 或更高版本，准备 Zig、cargo-zigbuild、`x86_64-unknown-linux-musl` 和 `aarch64-unknown-linux-musl` 目标。完成 Windows release 编译后运行 `.\scripts\package.ps1 -BuildLinux`。可通过 `-LinuxTargetDir` 单独指定交叉编译缓存位置。
- 预置远端 Host 时，本机 `NOUS_HOST_DIR` 应为绝对路径。相对于此目录，将 Linux CLI 放在 `x86_64-unknown-linux-musl/release/nous` 或 `aarch64-unknown-linux-musl/release/nous`，Windows CLI 放在 `x86_64-pc-windows-msvc/release/nous.exe`。只使用核验过的同版本程序。也可直接在远端安装 CLI 并配置 `binary`。
- Linux x86-64 GNU 桌面需 Linux 图形环境。在 Linux 构建后，桌面归档包含 `nous`、`nous-desktop`、图标、桌面入口和 `install.sh`。解压后运行 `bash install.sh` 做当前用户安装。
- macOS Apple 芯片版在原生 ARM64 构建机打包，分发前单独处理签名与公证。
- 参考 [手动构建工作流模板](../scripts/ci.yml.example) 中的依赖、构建命令和平台测试。

## 发布新版本

版本号取自 `Cargo.toml`。桌面标识为 `local.nous.App`。Windows 默认安装到 `%LOCALAPPDATA%\Programs\Nous`。

1. 同步更新包版本、锁文件与 `RELEASE.md`，执行测试和本地构建。
2. 运行 `scripts/package.ps1 -BuildLinux` 生成安装程序、便携包、Linux Host 归档和 `SHA256SUMS`。
3. 如需启用在线发布，在 `Cargo.toml` 的 `[package]` 下设置项目自己的 `repository` 地址并重新编译。格式为 `https://github.com/OWNER/REPO`。未设置时只进行本地验证。
4. 发布需使用与版本一致的 `vX.Y.Z` 标签。检查所有产物与校验值后再发布。

### 用 PowerShell 发布

在 Windows 的项目根目录中，用 PowerShell 7.4 及以上版本和已登录的 GitHub CLI 执行。默认只校验本机，传入 `-Publish` 才会创建草稿、上传文件、核对 GitHub 返回的哈希并发布。先推送与当前提交一致的正式标签。

```powershell
. ./scripts/toolchain.ps1
./scripts/publish.ps1
./scripts/publish.ps1 -Publish
```

## 发布检查

使用 Python 3.11 以上版本运行 `python tests/verify_packages.py`，核对四个产物的摘要、程序布局、许可与说明文件，并在本机建立一个临时离线会话。再使用同版本标签创建草稿，上传安装包、归档和 `SHA256SUMS`，检查下载内容与本地哈希后再发布。仅把实际构建的文件列入清单。不要上传登录资料、会话、开发缓存或个人日志。
