# TCAS 用户指南

欢迎使用 **TCAS（Traffic Collision Avoidance System）**。TCAS 面向在同一份 Git checkout 中并行运行多个编码 Agent（Claude Code、Antigravity CLI、OpenAI Codex CLI 等）的开发者，通过文件与目录租约、命令护栏、Git 钩子以及按会话精准提交，保证同一时刻每个托管文件只有一个写入者。

> 如果你正在寻找内部架构规格、协议细节和早期设计取舍，请移步 [实现设计文档（`docs/v1/`）](../v1/README.md)。本目录（`docs/guide/`）面向终端开发者，聚焦安装、日常协作、配置参考与故障排查。

## 文档导航

| 文档 | 内容摘要 | 适合人群 |
|---|---|---|
| [快速上手（`getting-started.md`）](getting-started.md) | 环境要求、源码编译安装、Claude Code / Antigravity CLI / Codex 插件集成、初始化首个 workspace、多 Agent 并行首次实战 | 初次使用 TCAS 的开发者 |
| [核心概念与工作流（`concepts-and-workflow.md`）](concepts-and-workflow.md) | `auto` 与 `strict` 模式、文件/目录租约与冲突判定、`acquire`/`wait`/`release`/`grant`/`transfer`、`brief` 协作约定、`exempt` 与 `unmanaged`、`tcas commit` 按会话提交与典型并行场景 | 希望深入掌握多会话协作机制的开发者 |
| [CLI 命令与配置参考（`cli-and-config.md`）](cli-and-config.md) | 全部 CLI 子命令与参数速查、全局 `--json` 与退出码（`0/1/3/4/5/6`）、`~/.tcas/config.toml` 与 `.tcas.toml` 逐项配置参考、配置模板、环境变量参考 | 日常查阅参数、定制项目规则与脚本集成 |
| [集成机制与故障排查（`integrations-and-troubleshooting.md`）](integrations-and-troubleshooting.md) | Claude Code、Antigravity CLI 与 Codex 钩子机制、与 ATC 调度器的集成、Bash 护栏与 Git hooks 行为、`tcas doctor` 诊断与常见排障清单 | 排查异常拦截、配置团队环境、结合 ATC 使用 |

## 推荐阅读路径

### 路径一：5 分钟跑通多 Agent 并行协作

1. 按 [快速上手](getting-started.md) 编译安装 `tcas` 与 `tcasd`，并安装 `claude`、`agy` 或 `codex` 插件。
2. 在项目目录执行 `tcas workspace open`，再运行 `tcas doctor` 确认一切就绪。
3. 跟随 [首次多 Agent 并行实战](getting-started.md#五多-agent-并行首次实战) 体验撞锁、后台等待与按会话提交。

### 路径二：定制团队仓库规则与高级协作

1. 阅读 [核心概念与工作流](concepts-and-workflow.md)，理解 `auto`/`strict` 模式、目录租约上限、`brief` 约定与 `unmanaged` 路径的取舍。
2. 参考 [CLI 命令与配置参考](cli-and-config.md#四配置文件参考)，在仓库根目录编写并提交 `.tcas.toml`。

### 路径三：排查拦截、遗留锁或结合 ATC 运行

1. 先执行 `tcas doctor` 与 `tcas status` 定位当前状态。
2. 对照 [集成机制与故障排查](integrations-and-troubleshooting.md) 中的钩子行为说明、ATC 协作说明和排障清单快速恢复。

## 当前支持范围一览

| Harness / 调度器 | 支持状态 | 说明 |
|---|---|---|
| **Claude Code** | 完整支持 | 内置插件，通过 `tcas plugin install claude` 安装，支持全部工具与生命周期钩子（要求 `>= 2.1.295`） |
| **Antigravity CLI（AGY）** | 完整支持 | 内置插件，通过 `tcas plugin install agy` 安装，支持编辑/读取/命令拦截与子 Agent 归属（要求 `>= 1.5.16`） |
| **OpenAI Codex CLI** | 完整支持 | 内置插件，通过 `tcas plugin install codex` 安装，支持 `apply_patch` 多路径与重命名拦截、Shell 护栏、自动审批与 Hook 信任持久化（要求 `>= 0.166.0`） |
| **ATC 调度器** | 配合使用 | ATC 的 `shared` 模式直接通过 `tcas --json` 预申请租约、隔离会话提交并协调锁冲突；TCAS 内置豁免 `~/.atc` 与 `$ATC_HOME` |

## 相关链接

- [项目主页（中文 README）](../../README.zh-CN.md)
- [Project Overview (English README)](../../README.md)
- [内部实现设计文档（`docs/v1/`）](../v1/README.md)
- [Harness 钩子实测记录（`tests/probe/RESULTS.md`）](../../tests/probe/RESULTS.md)
