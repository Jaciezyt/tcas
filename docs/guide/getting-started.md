# 快速上手

本指南带你完成 TCAS 的编译安装、编码 Agent 插件集成、初始化首个 workspace，并演练一次完整的多会话并行协作。

返回 [用户指南总览](README.md)。

---

## 一、环境要求

在开始之前，请确认本机满足以下条件：

- **操作系统**：macOS（`arm64` / `x86_64`）或 Linux（`x86_64` / `aarch64`；`tcasd` 通过 Unix Domain Socket 通信）。
- **Rust 工具链（仅源码编译需要）**：Rust **1.88** 或更高版本。若使用官方一键安装脚本安装预编译二进制，则无需安装 Rust。
- **Git**：建议使用支持配置式钩子（`hook.<name>.event` / `hook.<name>.command`）的较新版本 Git（如 Git 2.54+）。较旧版本的 Git 仍可使用 TCAS 的文件租约和 Bash 护栏，但不会安装配置式 Git hooks（`tcas doctor` 会如实报告）。
- **受支持的 Harness**：
  - **Claude Code**：最低要求 `2.1.295`（需要 hook 的 `onFailure` 支持；已实测 `2.1.327 - 2.1.331`）。
  - **Antigravity CLI（AGY）**：最低要求 `1.5.16`（已实测 `1.5.16`）。
  - **OpenAI Codex CLI（`codex`）**：最低要求 `0.166.0`（已实测 `0.166.0`）。

---

## 二、安装与构建

### 方式一：一键脚本安装（推荐）

在 macOS 或 Linux 终端执行以下命令，脚本会自动识别当前架构（`aarch64-apple-darwin`、`x86_64-apple-darwin`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl`），解析最新 GitHub Release 版本，下载预编译包并严格校验 SHA-256 摘要，随后将 `tcas` 与 `tcasd` 原子安装到 `~/.local/bin`：

```sh
curl -fsSL https://raw.githubusercontent.com/Jaciezyt/tcas/main/scripts/install.sh | sh
```

安装脚本默认开启 `--with-plugins`：若本机已有旧版 `tcasd` 运行会先安全停止守护进程；若探测到 `PATH` 中装有 `claude`、`agy` 或 `codex`，会自动执行 `tcas plugin install <harness>`；最后检查 `~/.local/bin` 是否在 `PATH` 中并运行 `tcas doctor` 验证健康状态。

常用选项与环境变量：

```sh
# 仅安装 tcas 与 tcasd 二进制，跳过自动安装插件
curl -fsSL https://raw.githubusercontent.com/Jaciezyt/tcas/main/scripts/install.sh | sh -s -- --no-plugins

# 指定安装版本、自定义二进制目录或镜像下载基址
TCAS_VERSION=v0.1.0 \
TCAS_INSTALL_DIR="$HOME/.local/bin" \
TCAS_RELEASE_BASE_URL="https://github.com/Jaciezyt/tcas/releases/download" \
  curl -fsSL https://raw.githubusercontent.com/Jaciezyt/tcas/main/scripts/install.sh | sh
```

支持的环境变量一览：
- `TCAS_INSTALL_DIR`：二进制安装目录（默认 `~/.local/bin`）
- `TCAS_VERSION`：指定安装的标签或版本号（默认通过 `releases/latest` 重定向及 GitHub API 回退自动解析最新 tag）
- `TCAS_RELEASE_BASE_URL`：Release 资产下载基址（默认 `https://github.com/Jaciezyt/tcas/releases/download`）
- `TCAS_HOME`：覆盖默认运行目录 `~/.tcas`

### 方式二：从源码编译安装

如果你希望从源码构建安装，执行以下命令即可把 `tcas`（CLI）与 `tcasd`（守护进程）一同安装到 `~/.cargo/bin`：

```sh
git clone https://github.com/Jaciezyt/tcas.git
cd tcas
cargo install --path crates/tcas
```

安装完成后，确认安装目录（`~/.local/bin` 或 `~/.cargo/bin`）已在 `PATH` 中，并验证命令可用：

```sh
which tcas tcasd
tcas --version
```

> **提示**：如果你使用 **Antigravity CLI（AGY）** 或 **OpenAI Codex CLI**，请务必确保 `tcas` 位于系统/用户的 `PATH` 中（例如 `~/.local/bin`、`~/.cargo/bin` 或 `~/.atc/bin`）。与 Claude Code 不同，AGY 的 `run_command` 与 Codex 的 Shell 工具都不会把插件自带的 `bin/` 目录加入 `PATH`。

---

## 三、安装 Harness 插件

TCAS 通过轻量级插件接入编码 Agent。插件文件内嵌在 `tcas` 二进制中，执行 `tcas plugin install` 时会自动写入 `~/.tcas/plugins/` 并调用对应 Harness 的 CLI 完成注册和启用。

> 该命令需要对应的 `claude`、`agy` 或 `codex` 命令已在 `PATH` 中，且**仅限用户在终端运行**（Agent 会话内无法执行，退出码 `6`）。

### 1. 集成 Claude Code

```sh
tcas plugin install claude
```

该命令会自动完成以下操作：
1. 将插件文件写入 `~/.tcas/plugins/claude/`，并在 `~/.tcas/plugins/.claude-plugin/marketplace.json` 生成本地 marketplace 清单。
2. 调用 `claude plugin marketplace add`（或 `update`）注册名为 `tcas` 的本地 marketplace。
3. 调用 `claude plugin install tcas@tcas`（已安装则 `update`），若处于禁用状态则自动执行 `enable`。

如果仅在开发或临时会话中试用，也可以用 `tcas plugin path claude` 获取目录并传给 `claude --plugin-dir`：

```sh
claude --plugin-dir "$(tcas plugin path claude)"
```

### 2. 集成 Antigravity CLI（AGY）

```sh
tcas plugin install agy
```

该命令会自动完成以下操作：
1. 将插件文件写入 `~/.tcas/plugins/tcas/`（包含 `plugin.json`、根目录 `hooks.json`、`bin/tcas` 和 `skills/tcas/SKILL.md`）。
2. 调用 `agy plugin install ~/.tcas/plugins/tcas`（安装到 `~/.gemini/config/plugins/tcas/`），确保 `bin/tcas` 具有可执行权限并启用插件。

### 3. 集成 OpenAI Codex CLI

```sh
tcas plugin install codex
```

该命令会自动完成以下操作（支持通过环境变量 `CODEX_HOME` 指定自定义配置目录，默认 `~/.codex`）：
1. 将插件文件写入 `~/.tcas/plugins/codex/`，并在 `~/.tcas/plugins/codex-marketplace/` 生成本地 marketplace（含 `.codex-plugin/plugin.json`、`hooks/hooks.json`、`bin/tcas` 和 `skills/tcas/SKILL.md`）。
2. 调用 `codex plugin marketplace add` 与 `codex plugin add tcas@tcas --json`，将插件缓存安装至 `$CODEX_HOME/plugins/cache/tcas/tcas/<version>/` 并启用 `[plugins."tcas@tcas"]`。
3. 通过本地 JSON-RPC 查询 `codex app-server` 的 `hooks/list`，将每个插件钩子的 `trusted_hash` 与 `trusted_content_hash` 无损写入 `$CODEX_HOME/config.toml` 的 `[hooks.state."<key>"]`，使钩子无需任何危险旁路参数即可自动生效。

### 4. 卸载 Harness 插件

当需要从某个（或全部）编码 Agent 移除 TCAS 插件时，可在用户终端执行：

```sh
tcas plugin uninstall claude   # 仅卸载 Claude Code 插件与本地 marketplace
tcas plugin uninstall agy      # 仅卸载 AGY 插件
tcas plugin uninstall codex    # 仅卸载 Codex 插件、marketplace 与 Hook 信任项
tcas plugin uninstall all      # 依次卸载 Claude Code、AGY 与 Codex 插件（幂等）
```

与 `install` 相同，`tcas plugin uninstall` 受 `user_only` 守卫保护（Agent 会话调用返回退出码 `6`），支持 `--json` 输出结构化清理详情。即便本机已卸载对应 Harness CLI，该命令也会安全兜底清理 `~/.tcas/plugins/`、插件缓存目录以及 `~/.claude/`、`~/.gemini/config/` 和 `$CODEX_HOME/config.toml` 下与 `tcas` 相关的条目，同时完整保留其他插件、用户其他 hooks、注释和配置。

### 5. 重启会话并运行健康检查

插件安装完成后，**重启正在运行的 Claude Code、AGY 或 Codex 会话**使其加载新钩子，然后执行诊断：

```sh
tcas doctor
```

`tcas doctor` 不会自动拉起 `tcasd`，它会一次性检查：
- `tcas` 与 `tcasd` 的运行状态和版本/协议是否一致
- 当前目录是否处于已打开的 workspace 以及各仓库 Git hooks 状态
- 本机 `git` 是否支持配置式钩子
- `claude`、`agy` 与 `codex` 的版本、插件/Hooks/Skills 安装启用与信任状态，以及 `tcas` 是否在 `PATH`
- 生效的豁免目录（exempt）以及配置文件是否存在语法错误或路径冲突

> **升级说明**：插件里的 `bin/tcas` 只是转发脚本，升级 `tcas` 本体后通常无需重装插件。但若更新了 `tcas` 版本且旧 `tcasd` 仍在后台运行，请执行 `tcas daemon stop` 重启守护进程以消除版本不匹配警告。

---

## 四、初始化首个 Workspace

TCAS 只保护你显式登记（open）的目录，不影响机器上其他项目。守护进程 `tcasd` 会在你首次执行 `tcas` 命令时自动在后台启动，无需手动配置开机自启。

### 场景 A：单个 Git 仓库

进入仓库任意子目录（或根目录）执行 `tcas workspace open`：

```console
$ cd ~/Code/my-app
$ tcas workspace open
opened /Users/me/Code/my-app (mode auto), 1 checkout:
  .           repo       main
```

不传路径参数时，如果当前目录位于 Git checkout 内，TCAS 会自动取该 checkout 的根目录（`git rev-parse --show-toplevel`）；如果不在任何 Git 仓库内，则取当前目录本身。

### 场景 B：包含多个仓库的父目录

如果你习惯从装着前后端多个仓库的父目录启动会话，可以直接对父目录执行 `open`：

```console
$ cd ~/Code/product
$ tcas workspace open
opened /Users/me/Code/product (mode auto), 3 checkouts:
  api/                repo        main
  api/vendor/proto/   submodule   (detached at 3f2a91c)
  web/                repo        main
```

TCAS 会自动递归发现子仓库、子模块和内部 worktree（默认最大扫描深度 `scan_depth = 4`），并为每个仓库安装配置式 Git hooks。

### 场景 C：并排多个不相邻的目录（多根 Workspace）

如果前端在 `~/Code/app-web`，后端在 `~/Code/app-api`，可以把它们纳入同一个 workspace，这样跨目录的租约和 Bash 对账全部互通：

```sh
cd ~/Code/app-web
tcas workspace open
tcas workspace add ../app-api
```

也可以一次性传入多个目录：

```sh
tcas workspace open ~/Code/app-web ~/Code/app-api
```

或者把 `roots = ["../app-api"]` 写进主目录的 `.tcas.toml` 中，后续执行 `tcas workspace open` 时会自动一并加载。

> **自动并入机制**：当会话的当前目录已经属于一个打开的 TCAS workspace 时，通过 Claude Code / Codex 的 `--add-dir`、`/add-dir`、`.claude/settings*.json` 的 `permissions.additionalDirectories`，或者 AGY 的 `workspacePaths` 附加的额外目录，会在钩子触发时**自动并入**该 workspace 成为持久化根目录（豁免目录、嵌套目录和超过 `open_max_checkouts` 的目录会被安全跳过）。

### 场景 D：严格模式打开

如果希望所有会话必须先用 `tcas lease acquire` 显式申请路径才能编辑文件，可以加上 `--strict`：

```sh
tcas workspace open --strict
```

随时可以用 `tcas workspace set mode auto` 或 `tcas workspace set mode strict` 动态切换。

---

## 五、多 Agent 并行首次实战

下面用两个并行终端窗口，演示两个 Agent 会话（以 Claude Code 为例，AGY 体验一致）如何在同一个仓库里安全协作。

### 第 1 步：准备 Workspace

在你的主终端打开目标仓库：

```sh
cd ~/Code/my-app
tcas workspace open
```

### 第 2 步：启动会话 A 并开始重构

在终端 1 启动 Claude Code（会话 A），让它重构 `src/auth/` 目录。会话 A 启动时，`SessionStart` 钩子会自动注入 TCAS 协作说明和当前 workspace 状态。

因为要改多个文件，会话 A 会先通过命令申请目录租约并附上 `--brief`：

```sh
tcas lease acquire src/auth/ --brief "Fix login redirect loop in src/auth"
```

输出示例：

```text
granted: src/auth/ (directory, 6 tracked files)
```

随后会话 A 编辑 `src/auth/session.ts`，TCAS 会放行编辑并同时记录 `src/auth/session.ts` 的文件级租约。

### 第 3 步：启动会话 B，触发撞锁与后台等待

在终端 2 启动另一个 Claude Code（会话 B），让它为登录接口增加审计日志，其中也需要修改 `src/auth/session.ts`。

1. 当会话 B 尝试调用编辑工具修改 `src/auth/session.ts` 时，`PreToolUse` 钩子在写入磁盘之前直接拦截，返回包含持有者与 `brief` 的拒绝信息：

   ```text
   tcas: src/auth/session.ts is leased by another session (claude:7958…, since 14:02).
     Their brief: "Fix login redirect loop in src/auth"
   It has uncommitted work in progress. Do not modify it by any other means, including Bash.
   If their brief already covers the change you were about to make, do not wait: tell the user.
   To wait for it, run this as a background command (Bash tool, run_in_background):
     tcas lease wait src/auth/session.ts --brief "<one line: what you need it for>"
   ```

2. 会话 B 看到对方的 `brief` 与自己的目标不重复，于是把等待命令放到后台运行（即便 Agent 忘了加后台参数，钩子也会自动把单独的 `tcas lease wait` 改写为后台运行）：

   ```sh
   tcas lease wait src/auth/session.ts --brief "Add audit log on login success"
   ```

3. 等待期间，会话 B 不会阻塞，可以先去修改不冲突的 `src/audit/logger.ts`；文件 `src/audit/logger.ts` 无人持有，在 `auto` 模式下首次编辑时自动取得租约。

### 第 4 步：在用户终端实时观测状态

你可以随时在自己的终端里运行 `tcas status` 或 `tcas lease who` 查看全局情况：

```sh
tcas status
tcas lease who src/auth/session.ts
```

`tcas status` 会显示活跃会话、各自持有的目录/文件租约、等待中的路径，以及任何未归属改动。

### 第 5 步：会话 A 按会话提交并释放租约，自动唤醒会话 B

会话 A 改完后，使用 `tcas commit` 只提交自己修改过的文件（不会误带会话 B 的 `src/audit/logger.ts`）：

```sh
tcas commit -m "fix(auth): resolve login redirect loop"
```

提交完成后，`src/auth/session.ts` 的文件租约自动释放；会话 A 顺手释放不再需要的目录租约：

```sh
tcas lease release src/auth/
```

此时，后台挂起的会话 B 立刻被唤醒并获得 `src/auth/session.ts` 的租约（输出中还会提示该文件在等待期间已被哪个新 commit 修改，提醒它先重读再编辑）。会话 B 接着完成修改并用 `tcas commit` 提交即可。

### 第 6 步：结束协作（可选）

如果不再需要 TCAS 保护该目录，确保所有会话已提交完毕后关闭 workspace：

```sh
tcas workspace close
```

---

## 六、彻底卸载 TCAS

如果希望从本机彻底移除 TCAS，请使用官方卸载脚本 `scripts/uninstall.sh`（不要直接只删 `tcas` 二进制，否则已打开仓库的 `.git/config` 中仍会保留 `include.path` 钩子引用，或 Agent 中残留插件配置）：

```sh
# 远程一键执行（非交互模式需显式传 --yes）
curl -fsSL https://raw.githubusercontent.com/Jaciezyt/tcas/main/scripts/uninstall.sh | sh -s -- --yes

# 或在本地仓库中运行（默认弹出交互确认）
./scripts/uninstall.sh
```

`uninstall.sh` 严格按以下顺序清理，确保不留坏钩子或残余配置：
1. **清理所有仓库 Git hooks**：综合 `tcas workspace list --json`、`$TCAS_HOME/workspaces.json` 与 `$TCAS_HOME/tcas.db` 发现全部受管仓库，先执行 `tcas git-hooks remove` 并兜底清除 `.git/config` 中的 `include.path "$TCAS_HOME/git-hooks.gitconfig"`。
2. **卸载全部 Agent 插件**：调用 `tcas plugin uninstall all`，并兜底清理 Claude Code、AGY 与 Codex 的插件缓存目录与配置注册项（不会误删其他无关插件或用户自定义 hooks）。
3. **停止后台守护进程**：执行 `tcas daemon stop` 并兜底检查 `$TCAS_HOME/tcasd.pid` 确保 `tcasd` 退出。
4. **删除数据目录**：移除 `$TCAS_HOME`（默认 `~/.tcas`，包含数据库、套接字、日志、插件与会话记录）。
5. **删除已安装二进制**：清理 `$TCAS_INSTALL_DIR`、`~/.local/bin`、`~/.cargo/bin`、`~/.atc/bin`、`/usr/local/bin` 及 `PATH` 中的 `tcas` 与 `tcasd`。

> **关于 `.tcas.toml`**：默认情况下，各项目根目录下的 `.tcas.toml` 不会被自动删除（脚本仅在汇总中列出提示）。如果确认希望一并删除受管工作区根目录下的 `.tcas.toml`，可传入 `--purge-workspace-config`。

---

## 下一步

- 深入了解租约规则、`strict` 模式、死锁处理与 `exempt`/`unmanaged`：[核心概念与工作流](concepts-and-workflow.md)
- 查阅全部命令参数、配置项与环境变量：[CLI 命令与配置参考](cli-and-config.md)
- 了解各 Harness 钩子细节、ATC 集成与排障方法：[集成机制与故障排查](integrations-and-troubleshooting.md)
