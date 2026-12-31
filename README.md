<p align="center"><img src="assets/nous.png" width="76" height="76" alt="Nous"></p>

<h1 align="center">Nous</h1>

<p align="center">One personal agent for your projects, on your own machine or over SSH.</p>

<p align="center">
  <strong><a href="https://github.com/old-zhuo/Nous/releases/download/v0.1.0/nous-windows-x64-setup.exe">Download for Windows</a></strong>
  &nbsp; · &nbsp; <a href="https://github.com/old-zhuo/Nous/releases/download/v0.1.0/nous-windows-x64.zip">Portable ZIP</a>
  &nbsp; · &nbsp; <a href="docs/build.md#linux">Linux</a>
  &nbsp; · &nbsp; <a href="docs/build.md#macos">macOS</a>
  &nbsp; · &nbsp; <a href="#quick-start">Quick start</a>
  &nbsp; · &nbsp; <a href="docs/guide.zh.md">中文使用指南</a>
</p>

Tell Nous what you want to get done. It can work through **Cell**, the built-in coding agent, or delegate to **Codex**, **Claude Code** or **Pi** on the project machine. Open the task to inspect the changes, then return to your conversation to decide what to do next.

> Where does the orders service format delivery dates for export? Find the implementation, its tests and the command to run them. Cite the files. Please don't edit anything or run the service yet.

**[How Nous runs tasks](docs/architecture.md#agent-harness)**  The Host manages sessions, queues and tool permissions. Cell runs the built-in model and tool loop. For external agents, Nous sends tasks through each agent’s native protocol, tracks progress and restores the session view when you reconnect.

## Downloads and platforms

| Platform | Nous 0.1.0 |
| --- | --- |
| Windows x64 | [Installer](https://github.com/old-zhuo/Nous/releases/download/v0.1.0/nous-windows-x64-setup.exe) or [portable ZIP](https://github.com/old-zhuo/Nous/releases/download/v0.1.0/nous-windows-x64.zip). Both include Desktop, CLI and Host. Tested on Windows 11 x64. |
| Linux | [Build from source](docs/build.md#linux) for the x86_64 desktop or an x86_64 / ARM64 Host and CLI. |
| macOS | [Build from source](docs/build.md#macos) on Apple silicon. |

[Release notes](https://github.com/old-zhuo/Nous/releases/tag/v0.1.0) · [SHA-256 checksums](https://github.com/old-zhuo/Nous/releases/download/v0.1.0/SHA256SUMS) · [简体中文](README.zh.md)

## Run from source

Use stable Rust from the project root. See the [build guide](docs/build.md) for platform dependencies.

```sh
cargo build --locked --bins
cargo run --locked --bin nous-desktop
```

Data is stored under `~/.nous`. Set `NOUS_HOME` to an absolute path to choose a profile. For SSH, provide local builds with `NOUS_HOST_DIR` or configure the remote CLI path.

## What you can do

- **Delegate work across projects.** Start with a goal in your personal conversation. Follow the task into its own project session, review tool output and respond to questions.
- **Investigate in parallel.** Ask Cell to send one read-only explorer to the implementation and another to the tests. Expand their traces, stop one task or press Esc to return to your draft. Sub Agent settings · [Roles and limits](docs/runtime.md#子智能体设置sub-agents)
- **Resume a draft.** Desktop saves drafts in the background and flushes pending changes when you close the window. Sidebar indicators distinguish running work from questions waiting for an answer.
- **Inspect and change code.** Read files, apply edits and run tests. Attach screenshots or documents, preview images and use a vision-capable model for image input.
- **Review a local checkout.** Open Files or Git in the right sidebar to locate files, browse commits and stage changes. Check the full staging area before committing.
- **Verify delegated work.** Declare the files to check, run a trusted command after delivery and attach its result. A completed task can still have a failed check. [Verification guide](docs/verification.md#m4-可验证委派)
- **Explore a different approach.** Open the conversation tree with `Ctrl+T`, preview a node or edit and resend an earlier message. Changing the active branch does not revert files on disk.
- **Pick up a task later.** Sessions live beside the checkout on the Host. Close the window, then reconnect from Desktop or follow the same task from the CLI while the Host is running.
- **Keep useful context.** Search previous exchanges, maintain [personal memory](docs/recollection.md), add [skills and extensions](docs/extensions.md) and inspect model usage.
- **Customize your workspace.** Change shortcuts, appearance, language and avatar. Preview [light and dark themes](docs/themes.md) before saving.

## Quick start

1. **Open Nous.** On Windows, run Setup and open Nous from Start. For the portable edition, extract the entire ZIP and launch `Nous.exe`. Keep `bin/nous.exe` in place. No compiler or development environment is required.
2. **Choose a model.** Open Settings → Model center → Channels & models → Connect provider on the local Host. Enter credentials only in settings. For an existing coding agent, check Agent management on the project Host.
3. **Give Nous a task.** Try the example above with your own project. If the name is ambiguous, include a Host and an absolute path. Review directory requests before granting access.
4. **Check the evidence.** Open the delegation from Activity to see the project files and commands. Use the Nous card to return to your conversation, or **+** beside a project to start a separate session.

> Work in trusted projects with a non-privileged account. Agents and extensions may run commands and modify files without asking first. Use OS isolation when you need an enforced read-only boundary.

## Models and accounts

Cell supports DeepSeek, OpenAI Responses, Anthropic Messages and Chat Completions compatible services, including local endpoints. OpenRouter and OpenCode Go presets are available. See [configuration examples](config.example.toml).

Choose a different executor for delegated tasks if needed. Each Host manages its own credentials. Existing external agents use their own sign-in and billing. OpenAI account sign-in is experimental. API charges and subscription entitlements are separate.

## CLI

Use `nous` on PATH, `.\bin\nous.exe` in a Windows portable directory, or `./target/release/nous` after building from source on Linux or macOS. Try this local check in a trusted project without a model key. Substitute the ID printed by `new` for `SESSION_ID`.

```sh
nous --version
nous new .
nous shell SESSION_ID "echo hello"
nous watch SESSION_ID
```

After configuring a model, start work from the terminal and inspect the session.

```sh
nous models --json
nous run --personal "Check the orders README for testing instructions. Only read files."
nous ls
nous show SESSION_ID --json
nous tree SESSION_ID
nous export SESSION_ID > transcript.md
```

## SSH

Check a trusted SSH alias using `ssh -T -oBatchMode=yes devbox echo ok`. Add it under Settings → Hosts & connections. Managed deployments use a matching CLI. For a manual deployment, place the CLI on the remote machine and set `binary` to its path. The local and remote machines keep separate projects and credentials. See [deployment](docs/architecture.md#deployment).

For a Linux Host with 0.1.0, [build the CLI on the remote machine](docs/build.md#linux) and set `binary` to its absolute path. This release distributes Windows packages only.

```sh
nous -H devbox ls
nous -H devbox remote --json
```

## Privacy and limits

Host data defaults to `~/.nous`. Set `NOUS_HOME` for a separate profile. Logs, prompts, command output and file excerpts can contain plain text. Switching providers can send existing context to a new endpoint. Model, search, fetch and remote image requests can share data with external services. Background work may continue to incur charges after closing Desktop. Check running tasks before upgrading.

## Documentation

[中文指南](docs/guide.zh.md) · [Agent runtime](docs/runtime.md) · [Architecture](docs/architecture.md) · [Context checkpoints](docs/epochs.md) · [Build from source](docs/build.md) · [Verification](docs/verification.md)

[Apache License 2.0](LICENSE)
