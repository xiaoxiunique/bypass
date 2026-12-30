<p align="center">
  <img src="assets/logo/logo.png" width="96" alt="bp">
</p>

<h1 align="center">bp</h1>

<p align="center"><strong>简体中文</strong> · <a href="README.en.md">English</a></p>

<p align="center">
  <strong>在终端里用中文提需求，让 DeepSeek、Kimi 或智谱 GLM 帮你改代码、跑测试。</strong>
</p>

<p align="center">
  <a href="#快速开始">快速开始</a> ·
  <a href="#接入模型">接入模型</a> ·
  <a href="#用测试自动验收">自动验收</a> ·
  <a href="#多仓库协作">多仓库协作</a> ·
  <a href="#常用操作">常用操作</a> ·
  <a href="#性能实测">性能实测</a>
</p>

<p align="center">
  <a href="assets/promo/bp-promo.mp4"><img src="assets/promo/bp-promo.gif" width="800" alt="演示如何在 bp 中途补充要求、临时提问和使用独立工作树"></a>
  <br>
  <sub>35 秒操作演示 · 点击查看带声音的清晰版</sub>
</p>

`bp` 是用 Rust 写的终端编程助手，仓库名叫 `bypass`。它能在项目里搜索代码、修改文件、运行命令。你可以随时补充要求，也可以给它一条测试命令，让它根据测试结果继续修。

比如，用户反馈「说好零点生效的优惠券，早上八点才能用」。假设相关测试在 `tests/test_coupon.py`，可以在 `bp` 里这样写。

```text
/goal --verify "pytest -q tests/test_coupon.py" 修复优惠券生效时间的时区问题，补上北京时间零点前后的边界测试。
```

每轮结束后，`bp` 都会运行指定的测试。测试失败，它就根据报错继续修。测试通过后，评估模型还会检查有没有补上零点前后的用例。

## 快速开始

### 安装

在 macOS 或 Linux 上，装好 Git、Rust 和 Cargo 后，可以从 `main` 分支安装最新版。

```sh
git clone https://github.com/xiaoxiunique/bypass.git
cd bypass
cargo install --path crates/bp-cli --locked
bp --help
```

如果安装后找不到 `bp`，请检查 `~/.cargo/bin` 是否在 `PATH` 中。

也可以直接安装发布版。`v0.1.0` 支持国内模型配置向导，子 Agent 独立工作树、`bp audit` 和 RPC v2 是在此版本之后加入的。

<details>
<summary>安装发布版（Homebrew、安装脚本或手动下载）</summary>

安装脚本需要能直接访问 GitHub Releases。如果下载需要登录，请先用有权限的账号克隆仓库，再按上面的步骤从源码安装。

macOS 和 Linux 上可以用 Homebrew 安装。包名是 `bypass`，安装后的命令是 `bp`。

```sh
brew install xiaoxiunique/tap/bypass
```

也可以用安装脚本下载预编译文件。脚本会校验 SHA-256，默认安装到 `~/.local/bin`。

```sh
curl -fsSL https://raw.githubusercontent.com/xiaoxiunique/bypass/main/scripts/install.sh | sh
```

如果终端访问 GitHub 较慢，可以在[发布页](https://github.com/xiaoxiunique/bypass/releases)手动下载压缩包和对应的 `.sha256` 文件。苹果芯片的 Mac 选 `aarch64-apple-darwin`，Intel Mac 选 `x86_64-apple-darwin`，Linux 按处理器架构选 `x86_64` 或 `aarch64`。校验后解压，将 `bp` 放进 `PATH` 中的目录。

</details>

### 第一次运行

> **运行前请留意**　`bp` 可以直接执行 Shell 命令和修改文件，不会逐项请求授权。`/plan` 会限制内置编辑工具，Git 工作树可以分开存放改动，两者都无法隔离 Shell 进程。处理不可信项目时，请使用容器或虚拟机。详见[安全说明](SECURITY.md)。

进入你自己的项目目录，运行 `bp`。还没配置模型时，按提示选择服务商、输入 [API Key](#接入模型)，再从列表中选择默认模型。进入对话后，可以先让它带你读一遍项目。

```text
先别改代码。帮我找到这个项目的启动入口，说明一次请求经过哪些模块，并标出对应的文件和函数。
```

运行中想补充要求，直接输入并按 **Enter**。如果希望它先把手上的事做完，再处理下一条，就按 **Tab**。下次回到同一目录，用 `bp -c` 继续上次的对话。

## 接入模型

首次配置向导支持以下国内服务商，也支持 OpenRouter。通过向导输入的密钥会在验证后写入本机的 `~/.config/bp/config.toml`，文件权限为 `0600`。

| 服务商 | 获取 API Key | 向导使用的接口地址 | 官方文档 |
|---|---|---|---|
| DeepSeek | [开放平台](https://platform.deepseek.com/api_keys) | `https://api.deepseek.com/v1` | [首次调用 API](https://api-docs.deepseek.com/zh-cn/) |
| Kimi（月之暗面） | [开放平台控制台](https://platform.kimi.com/console/api-keys) | `https://api.moonshot.cn/v1` | [API 概述](https://platform.kimi.com/docs/api/overview) |
| 智谱 GLM | [智谱开放平台](https://bigmodel.cn/usercenter/proj-mgmt/apikeys) | `https://open.bigmodel.cn/api/paas/v4` | [快速开始](https://docs.bigmodel.cn/cn/guide/start/quick-start) |

已经在用 OpenCode、CC Switch 或 magpie 的话，首次启动时可以按提示导入已有配置。导入默认关闭。之后也可以运行 `bp init` 重新检查环境、模型和 MCP 配置。在 macOS 上，`bp init` 还会检查并尝试启动定时任务服务。

### 用环境变量接入 DeepSeek

如果不想把密钥写入配置文件，可以用环境变量。在 Bash 或 Zsh 中运行下面这行命令，粘贴密钥后按回车。输入时不会显示密钥，关闭终端后需要重新设置。

```bash
read -rs DEEPSEEK_API_KEY && export DEEPSEEK_API_KEY
```

用 `bp models` 查看本机配置的模型，再通过 `--model` 直接启动，跳过首次配置向导。

```sh
bp models deepseek
bp --model deepseek/deepseek-flash
```

`bp` 也会自动识别 `OPENAI_API_KEY`、`ANTHROPIC_API_KEY` 和 `OPENROUTER_API_KEY`。对话中输入 `/model` 可切换模型，已有对话会保留。

### 手动配置服务商

运行 `bp config` 编辑配置。下面以智谱的通用 API 为例，先在终端设置 `ZHIPU_API_KEY`，再把以下内容写入配置文件。已有 `model` 字段时，修改原来那一行即可。模型 ID 请按账号实际可用的列表填写。

```toml
model = "glm/glm-5.4"

[provider.glm]
api = "openai-completions"
base_url = "https://open.bigmodel.cn/api/paas/v4"
api_key_env = "ZHIPU_API_KEY"
models = ["glm-5.4"]
```

`model` 的格式是 `服务商名/模型 ID`。这里的 `glm` 对应 `[provider.glm]`，后半段要与 `models` 中的名称一致。接入企业网关或本地模型时，按网关支持的协议选择 `openai-completions`、`openai-responses` 或 `anthropic`。更多示例见[模型与服务商配置](docs/USAGE.md#models-and-providers)。

项目可以用 `.bp/config.toml` 覆盖全局设置。共享项目配置时只写环境变量名，不要把密钥提交到仓库。

## 用测试自动验收

如果目标就是把现有测试修到通过，可以只给验收命令。下面的例子适合已经有 Git 提交的 Rust 项目。

```sh
bp --worktree --timeout 1800 --json \
  -p '/goal --verify "cargo test" --verify-timeout 10m --max-turns 6'
```

- `--worktree` 从当前 `HEAD` 新建独立的 Git 工作树，不带入尚未提交的修改。结束时如果有改动或新提交，`bp` 会保留工作树并打印路径。
- `--verify-timeout 10m` 给每次测试最多 10 分钟，`--max-turns 6` 最多尝试 6 轮。`--timeout 1800` 限制整个任务最多运行 1,800 秒。
- 只写 `--verify` 时，命令退出码为 0 就通过。再加上文字目标时，测试通过后还会由模型检查目标是否达成。

在脚本里，可以从 JSONL 输出中读取 `run_result` 事件。`verified` 表示验收通过。达到步数或轮数上限时，进程退出码为 `3`，整个任务超时则为 `124`。用 `bp cron log --json` 查看定时任务的执行记录。详见[任务结果与退出码](docs/USAGE.md#execution-results)。

### 控制费用

启动时加 `--max-cost 2`，或在对话里输入 `/budget 2`，就能把本次预算设为 2 美元。主会话、子 Agent 和辅助模型请求共用这笔预算。费用按模型定价和接口返回的用量估算，已发出的并发请求可能让总额超过上限。设置了预算却缺少价格或用量时，任务会停止并报告 `budget_unknown`。

长对话里，`bp` 会复用上一次请求的开头，让临时提问、摘要和部分子任务尽量命中模型服务的提示词缓存。输入 `/cache` 可查看命中率、估算节省的费用，以及哪段上下文发生了变化。

## 多仓库协作

### 在主任务进行时提问

假设你在 `web` 目录里改前端，后端项目目录叫 `api`，两个项目都用过 `bp`。

```text
/ask api 优惠券接口返回的时间戳是秒还是毫秒？之前为什么这样定？
/side 帮我看看刚才那段日志，哪个字段最早出现了时区偏差？
```

`/ask` 可以询问本机另一个正在运行的会话，也可以读取已关闭项目最近的会话记录。它依据已有上下文回答，不会在对方项目里执行工具。`/side` 则沿用当前上下文，能调用工具，临时对话不会写回主会话。

### 让多个子 Agent 并行改代码

```sh
bp --isolate-agents
```

启动后，可以让一个子 Agent 修复日期解析，另一个补回归测试。`bp` 最多同时运行 8 个子 Agent。每个有写权限的子 Agent 都会在 `~/.bp/worktrees/` 下获得独立的 Git 工作树，从当前提交开始，不带入主目录里未提交的修改。

用 `/agents` 查看进度，`/agent a1` 查看结果和可能重叠的文件，`/agent a1 diff` 预览改动。**子 Agent 的改动不会自动合并。** 选好要保留的修改后，让主 Agent 整合并重新运行测试。

默认情况下，子 Agent 共享当前目录。如果只想隔离某个子任务，可以给 `task` 传 `isolation: "worktree"`。详见[独立工作树](docs/USAGE.md#isolated-subagents)。

## 常用操作

在终端里运行 `bp` 后，输入 `/` 打开命令菜单。

| 操作 | 用途 |
|---|---|
| `Enter` / `Tab` / `Esc` | 立即补充要求、排到下一轮、打断当前任务 |
| `Shift+Tab` | 在规划和执行模式之间切换 |
| `Ctrl+V` | 粘贴剪贴板图片。macOS 可用本地 OCR 提取文字 |
| `@` / `#` | 选择项目文件，或引用 `.bp/features.md` 中的功能 |
| `/init` / `/features` | 编写项目的 `AGENTS.md`，或更新功能索引 |
| `/review` / `/oracle` | 审查未提交的修改，或请另一个模型复核方案 |
| `/undo` / `/redo` | 撤销或重做上一轮文件修改及对应对话 |
| `/auto` | 由监督模型根据进度安排下一步，`/auto stop` 停止 |
| `/loop --quiet 10m 检查构建状态` | 每 10 分钟检查一次，无变化时保持安静 |
| `/ps` / `/kill <id>` | 列出后台终端，或按编号停止其中一个 |
| `/status` / `/compact` | 查看上下文用量和费用，或压缩长对话 |
| `/sessions` / `/resume` / `/export` | 切换会话、跨项目恢复会话、导出 Markdown |
| `/mcp` / `/memory` | 管理当前会话的 MCP 服务，查看项目记忆 |

`bp` 能识别 Rust、Go、TypeScript、Python、Swift 和 Flutter 项目的检查与测试命令。没有单独设置超时的 Shell 命令运行超过两分钟后，会自动转到后台，结束时再通知当前会话。

## 脚本与扩展

- **单次执行**　`bp -p "检查当前修改，找出缺少测试的地方"` 会把最终回答写到标准输出。加 `--json` 可以逐行读取事件。
- **客户端集成**　`bp --rpc` 通过标准输入输出收发 JSONL。RPC v2 支持会话分支、任务控制、事件回放和状态恢复。参见[协议文档](docs/RPC.md)、[Python 示例](examples/rpc/python_client.py)和 [TypeScript 示例](examples/rpc/ts_client.ts)。
- **项目扩展**　可以用 `SKILL.md` 保存常用流程，在 `.bp/agents/` 下定义子 Agent，或通过 [Hooks](docs/USAGE.md#lifecycle-events) 接收任务状态。
- **本机审计**　`bp audit` 检查本机环境及 MCP、Skill、Hook 配置。`bp audit --json` 输出本地报告，`bp audit --ai` 会把报告发给模型分析。
- **授权分析**　`bp --reverse` 适用于自有或获授权的软件调试与兼容性分析。内置 16 份分析手册，详见[逆向分析模式说明](docs/REVERSE_MODE_SOP.md)。

## 性能实测

以下数据来自 2026 年 12 月 10 日的对照测试，使用搭载 M4 芯片、配备 16 GB 内存的 Mac，`bp` 的版本为 `04e9818`。17 个常规任务和 5 个带隐藏测试的多文件任务覆盖 Python、Rust、TypeScript、Go、Swift 和 Flutter。每个任务跑 3 次，同组工具使用相同模型，均通过了全部 66 次测试。

| 模型 | 工具 | 常规任务耗时 | 多文件任务耗时 | 峰值内存（常规 / 多文件） |
|---|---|---:|---:|---:|
| DeepSeek v4.1 Flash | **bp** | 14.7 秒 | 50.4 秒 | 21 / 21 MB |
| | OpenCode 1.19.4 | 20.7 秒 | 60.5 秒 | 623 / 640 MB |
| Claude Sonnet 5.5 | **bp** | 14.8 秒 | 31.6 秒 | 17 / 17 MB |
| | Claude Code 2.1.310 | 19.4 秒 | 33.6 秒 | 206 / 224 MB |
| GPT 6.1 Sol | **bp** | 31.5 秒 | 64.5 秒 | 17 / 18 MB |
| | Codex 0.156.1 | 34.5 秒 | 68.2 秒 | 140 / 141 MB |

以 DeepSeek 组为例，常规任务中 `bp` 和 OpenCode 每次分别输入约 3.6 万和 6 万个 Token，多文件任务分别是 6.3 万和 9.7 万。这里包含命中缓存的部分，实际费用还要看服务商的计价方式。

耗时、Token 数和峰值内存均取中位数。内存只统计助手进程的峰值 RSS，语言服务器和编译工具另计。测试没有加载个人指令、插件或 MCP 服务。完整方法和各组数据见[测试报告](bench/RESULTS.md)。

## 文档与许可

[完整使用手册](docs/USAGE.md) · [RPC 协议](docs/RPC.md) · [架构设计](docs/ARCHITECTURE.md) · [参与贡献](CONTRIBUTING.md) · [安全说明](SECURITY.md)

采用 [MIT 许可证](LICENSE)。项目使用了 OpenCode、Pi 和 Codex 的部分代码，详见[第三方声明](THIRD_PARTY_NOTICES.md)。
