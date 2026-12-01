# 集成机制与故障排查

本文说明 TCAS 如何与 Claude Code、Antigravity CLI（AGY）、OpenAI Codex CLI 及 ATC 调度器协作，详解 Bash 守卫与 Git hooks 的防护边界，并提供 `tcas doctor` 解读与常见故障排查清单。

返回 [用户指南总览](README.md)。

---

## 一、Claude Code 钩子工作机制

通过 `tcas plugin install claude` 安装后，插件位于 `~/.tcas/plugins/claude/`，并以本地 marketplace `tcas@tcas` 注册到 Claude Code（要求 Claude Code `>= 2.1.295`）。

### 1. 钩子事件与职责

所有钩子统一调用插件内的 `"${CLAUDE_PLUGIN_ROOT}/bin/tcas" hook claude`：

| 事件 | 匹配工具（matcher） | 失败策略 | 作用 |
|---|---|---|---|
| `SessionStart` | 无 | 默认 | 将 `export TCAS_SESSION="claude:<id>"` 写入 `CLAUDE_ENV_FILE`；收集 `--add-dir` 以及项目级 `.claude/settings.json` 与 `.claude/settings.local.json` 的 `permissions.additionalDirectories` 并入当前 workspace；向模型注入 workspace 说明与他人的租约摘要；处理 `/clear` 后的租约无缝接管 |
| `UserPromptSubmit` | 无 | 默认 | 激活会话、截取首条用户输入（非 `<task-notification>`）前 80 字符作为会话标题、投递待发通知 |
| `DirectoryAdded` | 无 | 默认 | 当用户在运行中执行 `/add-dir` 时，若当前目录已处于打开的 workspace，自动将新目录并入为持久化根 |
| `PreToolUse` | `Edit\|Write\|NotebookEdit\|MultiEdit` | `onFailure: "block"` | 拦截对 `~/.tcas` 和 `.tcas.toml` 的写入；对托管文件执行租约检查（`auto` 自动加锁、`strict` 校验已持有）；`tcasd` 不可达时失败即拒绝 |
| `PreToolUse` | `Bash` | `onFailure: "block"` | 自动批准安全 `tcas` 子命令；将单独运行的前台 `tcas lease wait` 通过 `updatedInput` 改写为 `run_in_background: true`；拦截危险 Git 命令与受保护路径；打开 Bash 对账窗口 |
| `PostToolUse` | `Edit\|Write\|NotebookEdit\|MultiEdit` | 默认 | 标记文件已编辑、检测是否改到了 workspace 外部仓库、达到 `hint_after_files` 时提醒先申请目录、投递待发通知 |
| `PostToolUse` | `Bash` | 默认 | 关闭前台 Bash 对账窗口并比对变更；后台命令则记录 `backgroundTaskId` 保持窗口并滚动对账 |
| `PostToolUse` | `Read\|Grep` | 默认 | 刷新自己持有租约的 `touched_at` 使用时间；当 `Read` 读到他人持有的文件时给出一次性「读取提示」（附对方 `brief`） |
| `PostToolUseFailure` | `Edit\|Write\|NotebookEdit\|MultiEdit\|Bash` | 默认 | 清理失败工具的进行中状态，对可能已部分执行的 Bash 命令仍完成对账 |
| `Stop` | 无 | 默认 | 关闭主 Agent 的进行中调用与已结束后台命令的窗口；会话转入 `idle`（触发「已提交且回合结束的显式租约可让出」判定） |
| `SubagentStop` | 无 | 默认 | 关闭该子 Agent 尚未关闭的工具调用窗口，不影响主会话状态 |
| `SessionEnd` | 无 | 默认 | 结束会话：释放干净租约，将未提交的脏文件租约转为 `orphaned`（若 `reason == "clear"` 则暂留给同进程紧随而来的新会话接管） |

> **轻量级零干扰**：对于未注册任何 workspace 的目录，或落入 `exempt` 目录的路径，`tcas hook` 仅读取本地 `~/.tcas/workspaces.json` 即直接退出，不连接也不拉起 `tcasd`。

---

## 二、Antigravity CLI（AGY）钩子工作机制

通过 `tcas plugin install agy` 安装后，插件源文件位于 `~/.tcas/plugins/tcas/`，并安装至 `~/.gemini/config/plugins/tcas/`（要求 `agy >= 1.5.16`）。与 Claude Code 相比，AGY 适配层专门处理了以下几个平台差异：

### 1. 插件目录与 `PATH` 要求

- AGY 原生插件要求 `hooks.json` 必须直接放在插件根目录（而非 `hooks/hooks.json`）。
- AGY 执行钩子时工作目录固定为插件根目录，因此钩子命令写作 `exec ./bin/tcas hook agy`（`exec` 消除中间 `sh` 进程，使 `tcas` 的父进程直接就是会话所属的 `agy` 进程），代理的真实目录从输入 JSON 的 `cwd` 字段读取。
- **重要**：AGY 的 `run_command` 不会把插件自带的 `bin/` 目录加入 `PATH`，因此请确保 `tcas` 可执行文件本身位于你的系统 `PATH` 中（如 `~/.cargo/bin`）。`tcas doctor` 会对此项做专门检查。

### 2. 工具映射与延迟上下文注入

| 类别 | 匹配的 AGY 工具名 |
|---|---|
| 编辑工具 | `edit_file`、`write_file`、`write_to_file`、`replace_file_content`、`multi_replace_file_content` |
| 读取工具 | `read_file`、`view_file`、`view_file_outline`、`view_code_item`、`grep_search`、`find_by_name`、`list_dir` |
| 命令工具 | `run_command` |

AGY 的钩子事件包括 `SessionStart`、`PreInvocation`、`PostInvocation`、`PreToolUse`、`PostToolUse` 与 `Stop`：
- **不介入放行格式**：在 AGY 的 `PreToolUse` 中，不介入放行必须输出 **0 字节空标准输出**并以退出码 `0` 退出（输出 `{}` 会被 AGY 视为非法决策而拦截）；其他生命周期钩子则输出 `{}` 或 `injectSteps`。
- **延迟通知注入（`defer_context`）**：AGY 的 `PostToolUse` 无法直接向模型注入上下文，因此读取提示、越界提醒和先申请提醒会先写入待发队列，在紧随其后的 `PostInvocation`（或下次 `PreInvocation`）通过 `injectSteps` 一次性注入模型。
- **后台等待自动改写**：拦截到单独的前台 `tcas lease wait` 时，返回 `{"decision": "allow", "overwrite": {"WaitMsBeforeAsync": 500}}` 将其转为后台运行。
- **后台对账窗口保留**：AGY 命令在 500ms 后转入后台时不会立刻触发 `PostToolUse`，而是先触发 `Stop(fullyIdle: false)`；TCAS 会将该调用的对账窗口提升为后台窗口保留，直到命令真正退出触发 `PostToolUse` 时再结算对账。
- **无 `SessionEnd` 与续接处理**：AGY 没有 `SessionEnd` 事件，会话退出由 `tcasd` 每 15 秒一次的进程存活检查自动收尾；续接会话（`agy -r`）直接从 `PreInvocation` 开始，TCAS 会自动接回其遗留租约并重新注入工作区说明。
- **子 Agent 归属（`invoke_subagent`）**：AGY 的子 Agent 拥有独立 `conversationId`，但与父会话共用同一个 `agy` 进程且 `lastUserInput` 恒为空。`tcasd` 自动通过 `session_alias` 将其映射到父会话，共享租约，避免父子互锁。
- **多根工作区自动并入**：当主 `cwd` 已属于某个 TCAS workspace 时，AGY 传入的 `workspacePaths` 中的其余目录也会自动并入为该 workspace 的持久化根。

---

## 三、OpenAI Codex CLI 钩子工作机制

通过 `tcas plugin install codex` 安装后，插件源文件位于 `~/.tcas/plugins/codex/`（本地 marketplace 位于 `~/.tcas/plugins/codex-marketplace/`），并缓存至 `$CODEX_HOME/plugins/cache/tcas/tcas/<version>/`（默认 `CODEX_HOME=~/.codex`，要求 `codex >= 0.166.0`）。

### 1. 插件安装、强制 Hook 信任与 `PATH` 要求

- **强制 Hook 信任机制**：Codex 0.166.0 默认将所有非托管钩子标为 `untrusted`（未信任时不执行）。`tcas plugin install codex` 在调用 `codex plugin marketplace add` 与 `codex plugin add tcas@tcas --json` 后，会自动启动本地 `codex app-server` 查询 `hooks/list`，并将全部 `tcas@tcas` 钩子的 `trusted_hash` 与 `trusted_content_hash` 无损写入 `$CODEX_HOME/config.toml` 的 `[hooks.state."<key>"]`，无需传入 `--dangerously-bypass-hook-trust`。
- **钩子启动与进程祖先链**：钩子命令写作 `exec "${PLUGIN_ROOT}/bin/tcas" hook codex`，消除中间 shell，使 `getppid()` 在无头 `codex exec` 与交互 TUI 模式下都直接指向会话级 `codex` 进程，支撑存活检查与环境变量清空后的祖先链回溯。
- **`PATH` 要求**：与 AGY 一样，Codex 的 Shell 工具不会把插件 `bin/` 加入 `PATH`，请确保 `tcas` 位于用户 `PATH` 中（`tcas doctor` 会自动检查）。

### 2. 工具与事件适配要点

| 事件 / 特性 | Codex 行为与 TCAS 处理方式 |
|---|---|
| `SessionStart` / `UserPromptSubmit` | 支持 `startup` / `resume` / `clear` / `compact` / `fork` 及 `--add-dir` 自动并入；通过 `hookSpecificOutput.additionalContext` 向模型注入 workspace 说明与待发通知 |
| `PreToolUse`（`apply_patch`） | 解析 `tool_input.command` 中 `*** Begin Patch ... *** End Patch` 内的全部 `Update File`、`Add File`、`Move to`（重命名源路径与目标路径双锁）与 `Delete File` 路径，相对 `cwd` 规范化后执行**全有或全无（all-or-nothing）**原子租约申请；拦截 `.tcas.toml` 与 `$TCAS_HOME` |
| `PreToolUse`（`Bash`）与 `PermissionRequest` | 执行与 Claude Code 相同的命令护栏与对账窗口逻辑；在 `-a on-request` 交互审批模式下，通过 `PermissionRequest` 返回 `decision.behavior = "allow"` 自动放行安全的非等待 `tcas` 子命令 |
| **自兜底失败即拒绝（Fail-closed）** | Codex 0.166.0 忽略 `onFailure: "block"`，在退出码 1、非法 JSON、超时或二进制缺失时默认放行（fail-open）。因此 `plugins/codex/bin/tcas` 与 `tcas hook codex` 采用短于配置超时的内部 deadline，在全部异常分支主动返回显式 `PreToolUse` `deny` JSON |
| **不支持后台 `tcas lease wait`** | Codex 的 `unified_exec` 命令提前 yield 后既不触发 `PostToolUse`，也不会在空闲回合结束后自动唤醒模型。因此拒绝提示中不引导 `tcas lease wait`（改为在后续回合收到释放通知），并对误调的前台 `tcas lease wait` 直接给出清晰拒绝提示防止卡死会话 |
| `PostToolUse`、`Stop`、`SubagentStop`、`SessionEnd` | Shell 非零退出仍走 `PostToolUse`；上下文不匹配失败的 `apply_patch` 及提前 yield 的 Shell 命令由 `Stop` / `SubagentStop` 统一关闭并对账；`SessionEnd` 遵循 Codex 强制夹紧的 3 秒超时上限（内部时限 2 秒） |
| 子 Agent 会话身份 | Codex 子 Agent 的 Shell 环境中 `CODEX_SESSION_ID` 为父会话 ID、`CODEX_THREAD_ID` 为子 Agent ID，`tcas` 优先读取 `CODEX_SESSION_ID`，确保父子共享 `codex:<session_id>` 租约 |

---

## 四、与 ATC 调度器的集成方式

[ATC](https://github.com/Jaciezyt/atc) 是建立在 TCAS 租约层之上的任务调度与编排系统。当 ATC 以 **`shared` 模式**（共享主工作区）调度多个无头 Worker（Claude Code 或 AGY）并行执行任务时，ATC 与 TCAS 的协作方式如下：

1. **确保工作区受管**：任务启动前，`atcd` 会清除外部会话环境变量，以用户身份执行 `tcas --json workspace open <roots...>` 确保共享目录由 TCAS 保护（若目录属于豁免目录或 `tcas` 不可用，ATC 会优雅降级为独立 worktree 隔离）。
2. **确定性会话身份与租约预申请**：`atcd` 为每个任务计算与 Harness 钩子一致的确定性会话 ID（`claude:<session_id>` 或 `agy:<conversation_id>`），通过设置 `TCAS_SESSION` 调用 `tcas --json lease acquire <scope...> --brief "<任务描述>"` 提前为 Worker 申请好允许编辑范围的租约。
3. **Worker 运行期保护**：无头 Worker 在受保护的工作区运行期间，其 Harness 插件的 `PreToolUse` 钩子、Bash 守卫和 Git hooks 全程生效。若 Worker 越出允许范围撞到其他任务的锁，会被 TCAS 当场拒绝，防止破坏同工作区其他并行任务。
4. **统一验证与 `tcas commit` 落地**：Worker 完成编辑后**不自行提交**，而是回报任务完成；`atcd` 在运行确定性检查通过后，代表该任务的 `TCAS_SESSION` 调用 `tcas --json commit -m "<msg>"` 只提交该任务修改过的文件，并自动释放租约。
5. **异常恢复与数据豁免**：
   - 当任务取消、改派或清理时，`atcd` 以用户身份调用 `tcas lease list --all`、`tcas lease transfer` 或 `tcas lease release --force` 处理租约。
   - TCAS 的内置豁免列表默认包含 **`~/.atc`** 与 **`$ATC_HOME`**，确保 ATC 自身状态与元数据目录不会被 TCAS 误管。

---

## 五、Bash 守卫与 Git Hooks 行为

编辑工具可以在写文件之前 100% 拦截，但 Shell 命令（`Bash` / `run_command`）可能以任意方式写磁盘。因此 TCAS 对 Shell 操作采用**三层防护**：

### 第一层：`PreToolUse` Bash 命令护栏

TCAS 内置 Shell 与 Git 语法解析器，能够看穿 `cd`、子 shell `(...)`、`bash -c "..."`、`env VAR=1 ...`、绝对路径 `/usr/bin/git`、`git -C`、`--work-tree`、`--git-dir` 以及 Git `alias.*` 展开。

1. **始终禁止的操作**（无论是否有其他会话）：
   - 写入或重定向到 `~/.tcas/`（`$TCAS_HOME`）或 workspace 内的 `.tcas.toml`（规则 `config`；`cat`/`ls`/`grep`/`rg`/`diff` 等只读命令读取除外）。
   - 在命令中设置 `TCAS_ALLOW`（规则 `tcas_allow`）。
   - 将 `tcas lease wait` 嵌在复合命令中前台执行（会拒绝并要求单独后台运行）。
2. **当同一 checkout 内存在其他会话租约时拦截的 Git 操作**：

   | 规则名 | 被拦命令示例 | 建议替代方式 |
   |---|---|---|
   | `add_all` | `git add -A`、`git add --all`、`git add -u`、`git add .`、`git add :/`、`git add -p`（无路径） | 仅暂存自己的文件 `git add <path>...`，或直接 `tcas commit -m "..."` |
   | `add_dir` | `git add <目录>` 且该目录下有他人持有的脏文件 | 明确列出自己的文件路径 |
   | `commit_all` | `git commit -a`、`git commit -am "..."` | 使用 `tcas commit -m "..."` |
   | `no_verify` | `git commit --no-verify` / `-n` | 去掉 `-n`，或使用 `tcas commit -m "..."` |
   | `commit_staged` | 不带路径的 `git commit` 且暂存区包含非本会话租约覆盖的文件 | 使用 `tcas commit -m "..."` |
   | `stash` | `git stash`、`git stash push`、`git stash -u`（`list`/`show`/`pop`/`apply`/`drop` 放行） | 保留各自工作区改动，不要整体 stash |
   | `reset_hard` | `git reset --hard` / `--merge` / `--keep` | 仅还原自己持有的文件：`git restore <path>...` |
   | `restore` | `git restore <路径>`、`git checkout -- <路径>` 覆盖到非本会话持有的路径（仅 `--staged` 放行） | 仅还原自己持有的文件 |
   | `discard` | `git checkout -f`、`git switch -f` / `--discard-changes` | 告知用户处理 |
   | `clean` | 不带 `-n` / `--dry-run` 的 `git clean` | 按文件名删除自己新建的文件 |
   | `switch` | `git switch`、`git checkout <分支>`、`git checkout -b` / `-B` / `--detach` / `--orphan` | 告知用户后再切分支 |
   | `rewrite` | `git rebase`、`git merge`、`git pull`、`git cherry-pick`、`git revert`、`git am`、非 `--check` 的 `git apply` | 告知用户处理 |
   | `worktree` | `git worktree remove/move <目标>` 且目标 worktree 内有他人租约 | 告知用户处理 |
   | `submodule` | `git submodule update` / `deinit` | 告知用户处理 |
   | `dynamic` | 含变量/命令替换的 Git 子命令或路径、shell 型 Git 别名（`!...`）、`eval "$x"`、`sh -c "$CMD"` | 写出明文命令与明确路径以便检查 |

3. **钩子自动批准的安全 `tcas` 子命令**（`[bash] approve_tcas = true` 时生效，且不能包含 `--force` / `-f`）：
   - `lease acquire`、`lease release`、`lease list`、`lease who`、`lease wait`
   - `status`、`workspace list`、`session list`、`exempt list`、`log`、`stats`、`doctor`、`whoami`
   - 注意：`tcas commit`、`tcas workspace open/add/close/remove` **不自动批准**，走 Harness 自身权限确认策略。

### 第二层：配置式 Git Hooks

打开 workspace 时（未加 `--no-git-hooks` 且本机 Git 支持配置式钩子），TCAS 将钩子定义写入 `~/.tcas/git-hooks.gitconfig`，并只在每个仓库的 `.git/config` 中追加一行 `include.path`。这种方式**不会覆盖**仓库原有的 `.git/hooks/` 或 `core.hooksPath`，与之和平共存。

安装的 7 个钩子及其行为：

| Git 钩子 | 作用 |
|---|---|
| `pre-commit` | 检查本次提交涉及的文件是否包含其他活跃会话持有的路径，有则拒绝提交。用户提交遗留（`orphaned`）文件时放行并给出提示；用户对活跃锁可用 `TCAS_ALLOW=1` 强制放行一次 |
| `post-commit` | 将本次提交通知 `tcasd`：自动释放提交者已变干净的隐式/等待租约，更新显式租约提交时间，清理对应遗留/停滞租约与未归属记录 |
| `pre-rebase` | 当同 checkout 存在其他会话租约时拒绝变基（用户可用 `TCAS_ALLOW=1` 放行） |
| `reference-transaction` | 在 `prepared` 阶段检测向 `refs/stash` 写入新 stash，有他人租约时在改动工作目录前拦截（受 `[git_hooks] guard_stash` 控制，用户可用 `TCAS_ALLOW=1` 放行） |
| `post-checkout` | 仅在分支切换（第 3 参数为 `1`）时记录分支变更并通知同 checkout 内持有租约的其他会话 |
| `post-merge` | 合并后记录事件并通知其他持有者 |
| `post-rewrite` | 变基等重写历史后通知其他持有者（`amend` 由 `post-commit` 处理） |

> 如果 `tcasd` 暂时不可达，Git hooks 会打印警告并放行，避免阻塞用户日常的 Git 操作。

### 第三层：Bash 事后对账（Reconcile）

在 `[bash] reconcile = true`（默认开启）时，每次非纯 `tcas` 的 Shell 命令执行前后，TCAS 会对当前 workspace 的所有仓库并行拍摄 `git status` 快照（含文件大小与修改时间）：
- **空闲文件被改动**：归属给执行该命令的会话并自动记为 `bash` 来源的隐式租约。
- **他人持有的文件被改动（越界 `overreach`）**：TCAS **绝不自动回滚或覆盖文件**，而是同时通知越界会话（要求停手、不要再动或擅自还原）和原持有者（附上完整命令文本，由持有者用 `git diff` 决定保留还是撤回）。
- **多会话并发跑 Bash 导致无法确定归属（`unattributed`）**：记录为未归属改动并在 `tcas status` 中列出。

---

## 六、`tcas doctor` 用法与解读

随时可以在任意目录运行：

```sh
tcas doctor
# 或输出机器可读 JSON
tcas doctor --json
```

`tcas doctor` 的重要特性是**只读诊断、绝不自动启动 `tcasd`**。输出包含七个区块：

1. **CLI 与守护进程（`tcas` / `tcasd`）**：显示双方版本号与协议版本；若发现版本不一致，会明确提示运行 `tcas daemon stop` 重启守护进程。
2. **当前 Workspace（`workspace`）**：显示名称、ID、模式、全部根目录，以及每个发现的仓库种类、分支和 Git hooks 是否已安装。
3. **Git 能力（`git`）**：实际在临时仓库中探测一次本机 `git` 是否支持配置式钩子（`config hooks: supported / NOT supported`）。
4. **Claude Code（`claude`）**：检测版本是否满足最低版本（`2.1.295`）及是否在已测范围内、插件目录完整性、`tcas@tcas` 安装与启用状态、缓存中 `bin/tcas` 可执行权限。
5. **Antigravity CLI（`agy`）**：检测版本是否满足最低版本（`1.5.16`）、插件目录完整性、安装目录 `hooks.json` 与 `bin/tcas` 权限、插件启用状态，以及 **`tcas` 是否在 `PATH` 中**。
6. **OpenAI Codex CLI（`codex`）**：检测版本是否满足最低版本（`0.166.0`）、插件目录完整性、`tcas@tcas` 启用态、`$CODEX_HOME/config.toml` 中 Hook 信任状态（`hooks trusted / UNTRUSTED`）、缓存中的 `hooks/hooks.json` / `skills/tcas/SKILL.md` / `bin/tcas` 可执行权限，以及 **`tcas` 是否在 `PATH` 中**。
7. **豁免列表与问题汇总（`exempt directories` / `problems` / `conflicts`）**：列出全部生效豁免项及来源，并集中报出 `config.toml` 或 `.tcas.toml` 语法错误、workspace root 落入豁免目录等冲突。

---

## 七、常见故障排查清单

### 1. 所有编辑都被拒绝，提示 `tcasd is not available`

- **原因**：`PreToolUse` 采用失败即拒绝（fail-closed）策略，避免守护进程挂掉时多个 Agent 静默覆写彼此文件。常见于沙箱禁用了 Unix Socket、`$TCAS_HOME` 权限异常或旧 socket 残留。
- **排查与修复**：
  ```sh
  tcas daemon status
  cat ~/.tcas/tcasd.log
  tcas daemon start
  ```
  如果仍无法启动且急需恢复工作，可在用户终端临时关闭该 workspace（`tcas workspace close --force`），或以 `TCAS_DISABLE=1` 启动新会话。

### 2. 升级 `tcas` 后提示 `version_mismatch` 或 `tcas doctor` 报版本不一致

- **原因**：新版 `tcas` CLI 连接到了仍在后台运行的旧版 `tcasd`。
- **修复**：在用户终端停止旧守护进程，下次任意命令会自动拉起新版 `tcasd`：
  ```sh
  tcas daemon stop
  tcas daemon start
  tcas doctor
  ```

### 3. 会话已经关了，但文件仍被锁住（`orphaned` 遗留租约）

- **原因**：原会话退出时该文件仍有未提交改动，TCAS 刻意保留租约以保护半成品不被其他会话覆盖。
- **修复**：先执行 `tcas status` 确认文件路径和改动内容，再三选一：
  - 提交或还原改动（文件变干净后遗留租约自动释放）：
    ```sh
    git diff <file>
    git commit -- <file>     # 或 git restore <file>
    ```
  - 转交给新会话接续处理：
    ```sh
    tcas lease transfer <file> --to <new-session-prefix>
    ```
  - 强制释放租约：
    ```sh
    tcas lease release --force <file>
    ```

### 4. 文件被标记为 `STALLED`（停滞租约）

- **原因**：持有会话进程仍在，但已超过 `stalled_after_secs`（默认 30 分钟）无任何活动且文件有未提交改动。
- **修复**：回到原会话继续完成并提交，或在用户终端使用 `tcas lease transfer <file> --to <session>` / `tcas session end <old-session>` 接管处理。

### 5. AGY 或 Codex 会话里 Agent 报告 `command not found: tcas`，或 Codex 钩子未触发（`hooks UNTRUSTED`）

- **原因**：
  - AGY 的 `run_command` 与 Codex 的 Shell 工具都不会把插件 `bin/` 目录加入 `PATH`。
  - 若升级 `tcas` 改变了可执行文件路径，或手动编辑了缓存内的 `bin/tcas` / `hooks/hooks.json`，Codex 计算出的文件哈希会与 `$CODEX_HOME/config.toml` 中记录的 `trusted_content_hash` 不一致，从而将钩子降级为 `untrusted`。
- **修复**：
  - 确认 `~/.local/bin` 或 `~/.cargo/bin` 已写入登录 Shell 配置（如 `~/.zshrc` / `~/.bashrc`）。
  - 若 `tcas doctor` 显示 `hooks UNTRUSTED`，重新运行 `tcas plugin install codex` 刷新信任哈希，并重启 Codex 会话。

### 6. 用户自己在终端 `git commit` / `git stash` / `git rebase` 被拒绝

- **原因**：仓库安装了 TCAS Git hooks 且 `[git_hooks] check_user = true`（默认开启），你的操作影响到了某个活跃 Agent 正在修改的文件。
- **修复**：
  - 推荐做法：只提交你自己的文件，如 `git commit -- README.md`。
  - 确认需要强制放行一次：
    ```sh
    TCAS_ALLOW=1 git commit -m "chore: urgent fix"
    ```
  - 如果希望永不检查用户本人的 Git 操作，在 `.tcas.toml` 中设置：
    ```toml
    [git_hooks]
    check_user = false
    ```

### 7. `tcas lease acquire <dir>/` 被拒并提示超过 `200` 个跟踪文件

- **原因**：防止单个会话一次锁定整个大仓库，`[lease] max_dir_files` 默认限制为 `200`。
- **修复**：根据提示里列出的各子目录文件数，改申请更精确的子目录或具体文件；若项目结构确实需要更大目录，可由用户在 `.tcas.toml` 中调高 `[lease] max_dir_files`，或由用户直接用 `tcas lease grant <session> <dir>/` 授予。

### 8. `tcas doctor` 显示 `git ... config hooks: NOT supported`

- **原因**：本机 Git 版本过旧，不支持 `hook.<name>.event` 配置式钩子语法。
- **影响与修复**：编辑工具拦截、Bash 命令护栏与事后对账仍完全可用；仅失去直接来自终端或脚本绕过 Bash 护栏时的 Git 钩子兜底。升级本机 Git 至支持配置式钩子的版本（如 Git 2.54+），然后执行 `tcas git-hooks install` 即可补装。

### 9. `tcas workspace open` 被拒：目录在豁免目录中或与其他 workspace 嵌套

- **在豁免目录中**（例如 `/tmp/...`）：临时目录和 `~/.tcas` / `~/.atc` / `~/.claude` / `~/.gemini` / `~/.codex` 默认内置豁免，无法打开为 workspace。若确实需要测试，可把项目移到普通目录，或在全局配置中调整 `[exempt]`。
- **与其他 workspace 根互相包含**：TCAS 规定不同 workspace 的根不能嵌套。若想改由上级父目录统一管理，请先 `tcas workspace close` 关闭原有的子仓库 workspace，再在父目录执行 `tcas workspace open`。

### 10. 确认会话身份是否被正确识别

若怀疑 Agent 命令被误判为用户（或用户被误判为会话），执行：

```sh
tcas whoami
```

- 在普通用户终端应输出 `user (no session)`。
- 在 Claude Code / AGY / Codex 会话的 Shell 工具内应输出 `session claude:...`、`session agy:...` 或 `session codex:...`。
- 若需临时排查或紧急脱离 TCAS 保护，可用 `TCAS_DISABLE=1 claude` / `TCAS_DISABLE=1 agy` / `TCAS_DISABLE=1 codex` 启动单次无保护会话，或通过 `claude plugin disable tcas@tcas` / `agy plugin disable tcas` / `tcas plugin uninstall codex` 停用插件。
