# CLI 命令与配置参考

本参考手册基于 TCAS 当前源码整理，覆盖所有命令行子命令与参数、全局 `--json` 输出、退出码、全局与工作区配置文件逐项说明以及环境变量。

返回 [用户指南总览](README.md)。

---

## 一、通用约定

### 1. 全局参数 `--json`

所有 `tcas` 子命令均支持全局参数 `--json`（可放在子命令前或后）：

```sh
tcas --json status
tcas lease list --all --json
tcas doctor --json
```

- 成功时，标准输出打印格式化后的 JSON 结果对象或数组。
- 当遇到 CLI 参数错误、权限不足（如 `user_only` / `session_only`）、目标不存在（`not_found`）、`tcasd` 不可达或服务端返回请求错误时，标准输出打印统一的错误封装：
  ```json
  {
    "ok": false,
    "error": {
      "code": "user_only",
      "message": "..."
    }
  }
  ```
- **业务状态非零退出码的结构化输出**（不包裹 `error`，直接输出对应结果对象，便于脚本读取完整状态）：
  - `tcas lease acquire` / `tcas lease wait` / `tcas lease grant` 在租约冲突被拒（退出码 `3`）、等待超时（退出码 `4`）、死锁（退出码 `5`）或目录过大等规则拒绝（退出码 `1`）时，直接输出 `AcquireResult` JSON（由 `"outcome"` 字段标识 `"granted"` / `"denied"` / `"timeout"` / `"deadlock"` / `"refused"` / `"cancelled"`）；
  - `tcas daemon status` 在守护进程未运行时（退出码 `1`）输出 `{ "running": false }`；
  - `tcas commit` 在某仓库提交失败时（退出码 `1`）输出包含各仓库 `"error"`、`"released"` 与 `"still_held"` 的提交结果对象。
- 流式例外：`tcas log --follow --json` 模式下，每条增量事件按行输出紧凑 JSON（NDJSON），便于管道流式处理。

### 2. 工作区定位与路径规则

- 大多数命令根据当前工作目录（`cwd`）自动推断所属 workspace；可用 `--workspace <名称|ID|路径>` 显式指定。
- 路径参数支持相对当前目录的相对路径或绝对路径。
- 输出中的路径：单根 workspace 显示相对该根目录的路径（多仓库时带子仓库前缀如 `web/src/app.ts`）；多根 workspace 前置根目录名（如 `app-backend/src/user.ts`）。
- 会话 ID 参数（如 `grant`、`transfer`、`session end`、`log --session`）支持传入唯一前缀（如 `claude:7958`）。

### 3. 调用者身份与权限边界

TCAS 通过以下顺序识别命令发起者（可用 `tcas whoami` 验证）：
1. 环境变量 `TCAS_SESSION`
2. 环境变量 `CLAUDE_CODE_SESSION_ID`（自动加前缀 `claude:`）
3. 环境变量 `ANTIGRAVITY_CONVERSATION_ID`（自动加前缀 `agy:`）
4. 环境变量 `CODEX_SESSION_ID`（优先于 `CODEX_THREAD_ID`，自动加前缀 `codex:`，保证 Codex 子 Agent 命令归属父会话）
5. 环境变量 `CODEX_THREAD_ID`（自动加前缀 `codex:`）
6. 进程祖先链匹配（`tcas` 上报各级父进程的 PID 与启动时间，若命中已登记的会话进程，即便环境变量被清空仍识别为该会话）
7. 以上均未命中，则视为**用户（`user`）**

权限划分：
- **所有人可用（只读/诊断）**：`status`、`workspace list`、`session list`、`lease list`、`lease who`、`exempt list`、`log`、`stats`、`git-hooks status`、`daemon status`、`doctor`、`whoami`、`plugin path`。
- **仅会话可用（Agent 操作）**：`lease acquire`、`lease wait`、`lease release`（不带 `--force`）、`commit`。用户直接运行时返回错误码 `session_only`（退出码 `1`），若需模拟会话可设置 `TCAS_SESSION`。
- **用户与会话均可用（会话受限）**：
  - `workspace open`：会话仅可打开当前所在 checkout 根目录或非仓库当前目录，不可带 `--strict` / `--no-git-hooks`，不可打开 `/` 或 `$HOME`，且发现的 checkout 数不能超过 `agents.open_max_checkouts`（默认 `8`）。
  - `workspace add`：会话一次仅可添加一个 checkout 根目录。
  - `workspace close`：会话只能关闭自己打开的 workspace，且整个 workspace 下不能有任何租约或其他活跃会话，不可使用 `--force`。
  - `workspace remove`：会话只能移除自己添加的非首个根目录，且被移除的该根目录下不能有任何租约（不检查同 workspace 其他根目录上的活跃会话），不可使用 `--force`。
- **仅用户可用（会话执行返回退出码 `6`）**：`workspace set`、`workspace close --force`、`workspace remove --force`、`lease grant`、`lease transfer`、`lease release --force`、`session end`、`exempt add`、`exempt remove`、`git-hooks install`、`git-hooks remove`、`plugin install`、`plugin uninstall`、`daemon stop`。

---

## 二、退出码一览

| 退出码 | 含义 | 典型触发场景 |
|---|---|---|
| `0` | 成功 | 命令正常完成；`lease acquire` / `lease wait` / `lease grant` 成功授予；`daemon stop` 在 daemon 未运行时也返回 `0` |
| `1` | 一般错误或规则拒绝 | 参数无效（`bad_request`）、协议版本不匹配（`version_mismatch`）、当前目录不在任何 workspace（`not_in_workspace`）、目标不存在（`not_found`）、目录文件数超限等拒绝（`refused`）、用户运行会话专属命令（`session_only`）、`tcasd` 不可用（`unavailable`）、`tcas commit` 某仓库提交失败、`tcas daemon status` 检测到 `tcasd` 未运行 |
| `3` | 租约被拒 | `lease acquire` / `lease grant` 存在冲突未授予（`Outcome::Denied`）；`tcas commit` 显式传入了不属于本会话租约的路径（`lease_denied`） |
| `4` | 等待超时 | `tcas lease wait` 到达超时时限仍未全部拿到租约（`Outcome::Timeout`） |
| `5` | 检测到死锁 | `tcas lease wait` 形成等待环路，被拒绝或中止（`Outcome::Deadlock`） |
| `6` | 权限不足（仅用户可用） | Agent 会话执行了仅限用户的命令，或超出了 Agent 允许管理的范围（`user_only`） |

---

## 三、完整 CLI 命令速查

### 1. Workspace 管理（`tcas workspace`）

| 命令与参数 | 权限 | 说明 |
|---|---|---|
| `tcas workspace open [paths...] [--strict] [--no-git-hooks]` | 用户 / 受限会话 | 登记 workspace。不传路径时取当前 checkout 根（或当前目录）。`--strict` 以严格模式开启；`--no-git-hooks` 跳过安装 Git 钩子（两个选项仅用户可用） |
| `tcas workspace add <dirs...> [--workspace <ws>]` | 用户 / 受限会话 | 向当前（或 `--workspace` 指定的）workspace 追加一个或多个根目录，自动发现仓库并安装 Git 钩子 |
| `tcas workspace remove <dir> [--force]` | 用户 / 受限会话 | 从所属 workspace 移除指定根目录（不能移除第一个根）。该根下仍有租约时需 `--force`（仅用户可用） |
| `tcas workspace close [path] [--workspace <ws>] [--force]` | 用户 / 受限会话 | 注销 workspace 并移除各仓库的 TCAS Git 钩子引用（同仓库其他 worktree 仍在受管时保留）。存在租约时需 `--force`（仅用户可用） |
| `tcas workspace list` | 所有人 | 列出所有已打开的 workspace、模式、开启者、根目录、仓库数、会话数与租约数 |
| `tcas workspace set <key> <value> [--workspace <ws>]` | 仅用户 | 修改运行时设置。当前支持的键为 `mode`，可选值 `auto` 或 `strict` |

常用示例：

```sh
# 打开当前仓库（默认 auto 模式）
tcas workspace open

# 以严格模式打开并跳过 Git hooks
tcas workspace open --strict --no-git-hooks

# 添加并排仓库到当前 workspace
tcas workspace add ../app-backend ../app-shared

# 切换模式
tcas workspace set mode strict
tcas workspace set mode auto --workspace my-app

# 强制关闭包含未清理租约的 workspace
tcas workspace close --force
```

### 2. 状态、日志与统计

| 命令与参数 | 权限 | 说明 |
|---|---|---|
| `tcas status [--workspace <ws>]` | 所有人 | 显示当前 workspace 概览、活跃/空闲/结束会话、全部租约、停滞与遗留状态、未归属改动（`unattributed`）及跨出 workspace 的编辑提示；同时会自动清理已变干净的遗留租约 |
| `tcas log [-n <N>] [--follow] [--session <S>] [--path <P>] [--workspace <ws>] [--all]` | 所有人 | 查看事件日志。`-n` 指定条数（默认 `50`）；`--follow` 每 500ms 持续追踪新事件；`--session` 按会话过滤；`--path` 按路径过滤；`--all` 查看所有 workspace 事件 |
| `tcas stats [--since <time>] [--until <time>] [--repo <repo>] [--workspace <ws>]` | 所有人 | 基于事件日志汇总争用热点、等待耗时、死锁/超时、显式申请覆盖率、目录租约命中率、Bash 越界、护栏与 Git hooks 拦截次数及 `TCAS_ALLOW` 放行次数 |

`tcas stats` 的 `--since` / `--until` 时间格式支持：
- 相对时长：`30m`、`24h`、`7d`、`2w`、`60s`、`1h30m`
- 全部历史：`all`
- 本地日期时间：`YYYY-MM-DD`（作为 `--until` 时解析为当日 `23:59:59.999`）、`YYYY-MM-DD HH:MM`、`YYYY-MM-DD HH:MM:SS`（日期与时间之间支持空格或 `T`）
- Unix 时间戳：10 位秒级时间戳或 13 位毫秒级时间戳

示例：

```sh
# 持续观察当前 workspace 实时事件
tcas log --follow

# 查看最近 7 天 api 仓库的争用与协作统计
tcas stats --since 7d --repo api
```

### 3. 租约操作（`tcas lease`）

| 命令与参数 | 权限 | 说明 |
|---|---|---|
| `tcas lease acquire <paths...> [--brief <text>]` | 仅会话 | 原子申请一个或多个文件/目录；已持有则续期并可更新 `brief`。撞锁返回退出码 `3` |
| `tcas lease wait <paths...> [--timeout <secs>] [--brief <text>]` | 仅会话 | 与 `acquire` 相同，但遇冲突时保持连接等待直至全部授予（`0`）、超时（`4`）或死锁（`5`）。`--timeout` 默认取 `wait.default_timeout_secs`（`1800` 秒），上限受 `wait.max_timeout_secs`（`14400` 秒）约束 |
| `tcas lease release [paths...] [--all] [--force]` | 会话（`--force` 仅用户） | 释放租约。不带 `--force` 时仅释放本会话租约：释放目录会保留其下脏文件租约，`--all` 释放全部目录与干净文件租约，显式点名脏文件则释放并警告；`--force` 允许用户强制收回任意会话的指定路径租约并通知原持有者 |
| `tcas lease list [--all] [--workspace <ws>]` | 所有人 | 会话默认只列自己的租约（加 `--all` 列全部）；用户默认列全部 |
| `tcas lease who <paths...>` | 所有人 | 查询每条路径的持有者、来源、持有时间与 `brief`；若路径不受管，精确说明原因（豁免目录、Git 忽略规则来源与行号、`.tcas.toml` 的 `unmanaged` 规则、`.git` 目录或位于 workspace 之外） |
| `tcas lease grant <session> <paths...> [--brief <text>]` | 仅用户 | 为指定会话授予租约（不受 `max_dir_files` 限制），并向该会话排队通知 |
| `tcas lease transfer <paths...> --to <session>` | 仅用户 | 将指定路径的租约（活跃、停滞或遗留均可）转交给目标会话，双方均收到通知 |

### 4. 按会话提交（`tcas commit`）

| 命令与参数 | 权限 | 说明 |
|---|---|---|
| `tcas commit -m\|--message <msg> [paths...]` | 仅会话 | 仅提交本会话改过的文件（按仓库分别执行 `git add --` 与 `git commit --only`）。省略 `paths` 时提交本会话全部脏文件；传入目录时展开为该目录下本会话改过的文件；传入未持有的路径返回退出码 `3` |

### 5. 会话管理（`tcas session`）

| 命令与参数 | 权限 | 说明 |
|---|---|---|
| `tcas session list [--all]` | 所有人 | 列出活跃、空闲以及仍持有遗留租约的会话；加 `--all` 包含已结束且无租约的历史会话 |
| `tcas session end <session>` | 仅用户 | 手动结束指定会话：干净的租约立即释放，有未提交改动的文件租约转为 `orphaned` |

### 6. 豁免目录管理（`tcas exempt`）

| 命令与参数 | 权限 | 说明 |
|---|---|---|
| `tcas exempt list` | 所有人 | 列出所有生效的豁免目录及其来源（内置、全局配置、各 workspace 配置），并报告配置错误或与现有 root 的冲突 |
| `tcas exempt add <path>` | 仅用户 | 将目录写入 `~/.tcas/config.toml` 的 `[exempt] paths` 并立即生效（若目录包含已打开的 workspace root 会被拒绝） |
| `tcas exempt remove <path>` | 仅用户 | 从 `~/.tcas/config.toml` 的 `[exempt] paths` 移除指定目录（内置豁免项无法由此命令删除，需在配置中设 `[exempt] builtin = false`） |

### 7. 插件、Git 钩子、守护进程与诊断

| 命令与参数 | 权限 | 说明 |
|---|---|---|
| `tcas plugin install <claude\|agy\|codex>` | 仅用户 | 生成插件文件到 `~/.tcas/plugins/` 并调用对应 Harness CLI 注册、更新、启用插件及持久化信任态 |
| `tcas plugin uninstall <claude\|agy\|codex\|all>` | 仅用户 | 卸载对应（或全部）Harness 插件与本地 marketplace，并在 CLI 缺失时兜底无损清理残留目录与配置条目 |
| `tcas plugin path <claude\|agy\|codex>` | 所有人 | 生成（如需要）并打印对应 Harness 插件目录路径，便于调试 |
| `tcas git-hooks install [repo]` | 仅用户 | 为指定仓库（省略时为当前仓库，或当前 workspace 全部仓库）添加 `include.path` 启用配置式 Git hooks |
| `tcas git-hooks remove [repo]` | 仅用户 | 仅移除 TCAS 写入的 `include.path` 行，不影响仓库原有配置和钩子 |
| `tcas git-hooks status [repo]` | 所有人 | 检查本机 Git 是否支持配置式钩子，以及目标仓库是否已安装 TCAS Git hooks |
| `tcas daemon start` | 所有人 | 在后台启动 `tcasd`（若已运行则报告 PID） |
| `tcas daemon stop` | 仅用户 | 停止运行中的 `tcasd`（未运行时返回退出码 `0`） |
| `tcas daemon status` | 所有人 | 显示 `tcasd` 版本、PID、运行时长、home 路径、workspace 数、活跃会话数与等待数（未运行时退出码为 `1`） |
| `tcas doctor` | 所有人 | 全面检查安装、守护进程、当前 workspace、Git、Claude Code / AGY / Codex 插件与豁免配置（**绝不自动启动 `tcasd`**） |
| `tcas whoami` | 所有人 | 显示 `tcasd` 识别出的当前调用者身份（`user (no session)` 或 `session <id>`），用于排查身份识别问题 |

> **内部隐藏命令**：`tcas hook <harness>`、`tcas git-hook <name> [args...]` 与 `tcas daemon run` 为插件钩子、Git 钩子和守护进程拉起流程内部调用，日常无需手动执行。

---

## 四、配置文件参考

TCAS 在没有任何配置文件时即可凭默认值正常工作。所有配置修改后，无需重启 `tcasd`，下一次请求会自动检测并重新加载。

> **防篡改保护**：Agent 会话无法通过编辑工具或可识别的 Shell 命令修改 `~/.tcas/` 下的任何文件，也无法修改 workspace 内的 `.tcas.toml`（一律被钩子拒绝）。

### 1. 全局配置：`~/.tcas/config.toml`

（若设置了 `TCAS_HOME`，则为 `$TCAS_HOME/config.toml`）

| 配置项 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `[daemon] liveness_interval_secs` | 整数（秒） | `15` | 后台会话进程存活检查、停滞状态同步与过期数据清理的时间间隔（最小生效值为 `1`） |
| `[daemon] event_retention_days` | 整数（天） | `30` | SQLite 中 `event` 事件日志的保留天数；设为 `0` 表示不自动清理旧事件 |
| `[defaults] mode` | 字符串 | `"auto"` | 新建 workspace 未单独指定模式时的默认模式（`"auto"` 或 `"strict"`） |
| `[exempt] builtin` | 布尔值 | `true` | 是否启用内置豁免列表（`/tmp`、`/var/tmp`、`$TMPDIR`、Linux `/dev/shm`、`~/.tcas`、`$ATC_HOME`、`~/.atc`、`~/.claude`、`~/.gemini`、`~/.codex`、`$CODEX_HOME`） |
| `[exempt] paths` | 字符串数组 | `[]` | 额外全局豁免目录列表，必须为绝对路径或以 `~` 开头（例如 `["~/scratch", "/opt/generated"]`） |
| `[agents] workspace_open` | 布尔值 | `true` | 是否允许 Agent 会话自行执行 `tcas workspace open` 和 `tcas workspace add` |
| `[agents] open_max_checkouts` | 整数 | `8` | Agent 打开或添加一个目录时（含 Harness 自动并入目录），该目录下允许包含的最大 checkout 数量 |

### 2. 工作区配置：`<root>/.tcas.toml`

位于 workspace **第一个根目录**下的 `.tcas.toml` 支持全部字段，可直接提交进仓库与团队共享：

| 配置项 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `mode` | 字符串（可选） | 继承全局 `[defaults] mode` | 工作区模式：`"auto"` 或 `"strict"`。注意：`tcas workspace set mode` 写入数据库的值优先级高于此字段 |
| `roots` | 字符串数组 | `[]` | 相对本 `.tcas.toml` 所在目录的额外根目录，在 `tcas workspace open` 时自动一并加入 |
| `hint_outside` | 布尔值 | `true` | 会话位于当前 workspace 内、但用编辑工具修改了 workspace 外部的某个 Git checkout 时，是否向其提示一次（并记录在 `tcas status`） |
| `exempt` | 字符串数组 | `[]` | 相对本 `.tcas.toml` 所在目录的豁免子目录（如 `["scratch/"]`），目录内不发租约、不拦截、不对账 |
| `unmanaged` | 字符串数组 | `[]` | 被 Git 跟踪但无需发租约的文件 glob 模式（如 `["pnpm-lock.yaml", "**/*.snap"]`） |
| `[repos] scan_depth` | 整数 | `4` | 从 workspace 根目录向下递归发现嵌套 Git 仓库/子模块的最大目录深度 |
| `[bash] reconcile` | 布尔值 | `true` | 是否在每次 Bash/`run_command` 调用前后拍 `git status` 快照进行事后对账 |
| `[bash] git_guard` | 布尔值 | `true` | 是否在 `PreToolUse` 中启用危险 Git 命令护栏 |
| `[bash] approve_tcas` | 布尔值 | `true` | 是否由钩子自动批准 Agent 可用的安全 `tcas` 子命令，以及自动将前台 `tcas lease wait` 改写为后台运行 |
| `[bash] background_window_secs` | 整数（秒） | `60` | 后台 Bash 命令启动后多少秒内被视为「正在进行的调用」（用于阻止其间隐式租约被抢占） |
| `[git_hooks] enabled` | 布尔值 | `true` | 打开 workspace 或发现新仓库时是否自动安装配置式 Git hooks |
| `[git_hooks] guard_stash` | 布尔值 | `true` | 是否通过 `reference-transaction` 钩子拦截并发场景下的 `git stash` |
| `[git_hooks] check_user` | 布尔值 | `true` | 是否同样检查用户在终端发起的 `git commit`、`git rebase` 和 `git stash`；设为 `false` 则仅检查 Agent 会话 |
| `[lease] explicit_idle_secs` | 整数（秒） | `1800` | 显式租约（含目录租约）在路径干净且连续空闲超过该秒数后，允许在他人申请时让出 |
| `[lease] waited_grace_secs` | 整数（秒） | `600` | 通过 `tcas lease wait` 等来的文件租约授予后的保护宽限期 |
| `[lease] stalled_after_secs` | 整数（秒） | `1800` | 持有未提交改动文件的会话超过该秒数无活动时，标为 `stalled`（停滞） |
| `[lease] max_dir_files` | 整数 | `200` | Agent 单次申请目录租约允许覆盖的最大 Git 跟踪文件数 |
| `[brief] require` | 布尔值 | `false` | 为 `true` 时，`tcas lease acquire` 必须携带非空 `--brief`，否则拒绝 |
| `[brief] broadcast` | 布尔值 | `true` | 会话携带新 `brief` 成功 `acquire` 时，是否向同 workspace 的其他活跃会话广播开工通知 |
| `[brief] max_chars` | 整数 | `200` | `brief` 文本保留的最大字符数 |
| `[brief] hint_after_files` | 整数 | `3` | `auto` 模式下连续未预先申请而修改到第几个文件时发出一次先申请提醒；`0` 表示关闭提醒 |
| `[wait] default_timeout_secs` | 整数（秒） | `1800` | `tcas lease wait` 未指定 `--timeout` 时的默认超时时间 |
| `[wait] max_timeout_secs` | 整数（秒） | `14400` | `tcas lease wait --timeout` 允许设置的最大上限（4 小时） |

#### 多根目录与子仓库的 `.tcas.toml` 合并规则

如果 workspace 包含多个根目录或嵌套子仓库，除第一个根目录之外的其他根目录和每个子仓库根目录下也可以放置各自的 `.tcas.toml`：
- 这些次级 `.tcas.toml` 中的 `exempt` 与 `unmanaged` 会按各自所在目录为基准，与主配置合并生效。
- `mode`、`roots` 以及 `[repos]`、`[bash]`、`[git_hooks]`、`[lease]`、`[brief]`、`[wait]` 仅读取第一个根目录的 `.tcas.toml`。

---

## 五、可直接复制的配置模板

### 模板 A：个人全局配置（`~/.tcas/config.toml`）

```toml
[daemon]
liveness_interval_secs = 15
event_retention_days = 30

[defaults]
mode = "auto"

[exempt]
builtin = true
paths = ["~/scratch", "~/playground"]

[agents]
workspace_open = true
open_max_checkouts = 8
```

### 模板 B：单仓库常规团队配置（`<repo>/.tcas.toml`）

```toml
mode = "auto"
exempt = ["tmp-experiments/"]
unmanaged = ["pnpm-lock.yaml", "Cargo.lock", "**/*.snap"]

[lease]
explicit_idle_secs = 1800
waited_grace_secs = 600
stalled_after_secs = 1800
max_dir_files = 200

[brief]
require = false
broadcast = true
hint_after_files = 3

[git_hooks]
enabled = true
guard_stash = true
check_user = true
```

### 模板 C：严格模式与多目录联调配置（`<first-root>/.tcas.toml`）

```toml
mode = "strict"
roots = ["../app-backend", "../app-shared"]
hint_outside = true
unmanaged = ["package-lock.json", "generated/**/*.ts"]

[repos]
scan_depth = 4

[brief]
require = true
broadcast = true
max_chars = 200

[wait]
default_timeout_secs = 1800
max_timeout_secs = 7200
```

---

## 六、环境变量参考

### 核心用户环境变量

| 环境变量 | 适用对象 | 说明 |
|---|---|---|
| `TCAS_HOME` | `tcas`、`tcasd`、插件、Git hooks | 覆盖默认数据目录 `~/.tcas`。用于多实例隔离或自动化测试。数据目录权限固定为 `0700`，包含 `tcasd.sock`、`tcasd.pid`、`tcas.db`、`workspaces.json`、`config.toml`、`tcasd.log`、`sessions/`、`plugins/` 与 `git-hooks.gitconfig` |
| `TCAS_DISABLE` | Harness 启动环境 | 设为任意非空值（如 `TCAS_DISABLE=1 claude` 或 `TCAS_DISABLE=1 agy`）时，该会话的所有 TCAS 钩子直接旁路放行。必须在启动 Harness 进程时设置，Agent 在工具的 Shell 里设置无效 |
| `TCAS_ALLOW` | 用户终端 Git 命令 | 设为非空且非 `"0"`（如 `TCAS_ALLOW=1 git commit -m "..."`）时，允许**用户**单次绕过 TCAS 的 `pre-commit`、`pre-rebase`、`stash` 钩子检查，并在日志中记一条 `git.override` 事件。Agent 会话设置 `TCAS_ALLOW` 会被 Bash 护栏拒绝，且在 Git hooks 中对会话无效 |
| `TCAS_SESSION` | CLI / 外部调度器 | 显式声明当前命令的会话 ID（如 `claude:<sid>`、`agy:<sid>` 或自定义标识）。Claude Code 的 `SessionStart` 钩子会自动写入 `CLAUDE_ENV_FILE`；ATC 等外部调度器也通过设置此变量以指定会话身份执行 `lease acquire` / `commit` |

### 辅助与外部识别环境变量

| 环境变量 | 说明 |
|---|---|
| `TCAS_BIN` | 插件转发脚本 `bin/tcas` 优先查找的 `tcas` 可执行文件路径（查找顺序：`$TCAS_BIN` -> `$TCAS_HOME/bin/tcas` -> 安装插件时写入的构建路径 -> `PATH`） |
| `CLAUDE_CODE_SESSION_ID` | Claude Code 注入的会话 ID，作为 `TCAS_SESSION` 的后备来源（自动加前缀 `claude:`） |
| `ANTIGRAVITY_CONVERSATION_ID` | Antigravity CLI（AGY）在 `run_command` 中注入的会话 ID，作为 `TCAS_SESSION` 的后备来源（自动加前缀 `agy:`） |
| `CODEX_SESSION_ID` / `CODEX_THREAD_ID` | OpenAI Codex CLI 在 Shell 与 Git 钩子中注入的会话环境变量（优先取 `CODEX_SESSION_ID`，自动加前缀 `codex:`） |
| `CODEX_HOME` | 覆盖 Codex 默认配置目录 `~/.codex`；`tcas plugin install/uninstall codex`、`tcas doctor`、`tcas hook codex` 及内置豁免列表均自动尊重该变量 |
| `ATC_HOME` / `TMPDIR` | 当 `[exempt] builtin = true` 时，自动加入内置豁免目录列表 |
