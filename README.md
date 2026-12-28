# Agent Orch

在一个桌面窗口里指挥本机的编程 Agent。Agent Orch 把 [Claude Code](https://claude.com/claude-code) 和 Codex 这类命令行工具接到同一个界面：选项目、选模型、描述任务，然后看它干活、审批操作、检查改动，不满意就回退。

用 Rust 编写，界面基于 GPUI。任务由后台的 daemon 执行，关掉窗口也不会中断。

![Agent Orch 的新建任务页](docs/images/screenshot.png)

## 功能

**任务**

- 多个项目、多个任务可以同时运行；侧边栏按「今天 / 昨天 / 更早」分组，支持搜索、重命名和移除
- 模型、推理强度和访问模式都从本机 CLI 实时读取，CLI 有什么就显示什么，并标出不指定时实际生效的默认模型和强度；已有任务可以在同一个 Agent 内随时调整
- 模型菜单按 Agent 分栏，可以搜索全部模型；点星标收藏常用模型，之后在收藏栏里直接选
- 输入框里打 `/` 列出当前 Agent 的指令和技能（包括项目里自己写的），接着打字筛选，选中后写进输入框；Codex 没有斜杠指令，列出的是它的技能，以 `$名字` 的形式写入
- 任务运行时可以继续输入：排队等这一轮结束，或者打断它立即纠偏
- 后台服务意外退出（崩溃、关机）时，没做完的一轮会标明已中断，已经输出的内容和改动都保留；还在排队的消息不会自动执行
- 消息没发出去时（后台没连上、Worktree 建不了等），会连同原因留在输入框上方，可以把文字和图片放回去重发
- 直接粘贴图片作为附件，不支持的格式和过大的图片会自动转换
- 对话流式显示思考过程、Markdown 回复、工具调用及其结果；连续的操作归成一组，每一步可以展开看命令、输出或改动
- 一轮结束后，过程收成一行「用时 …」，只留下最终回复；点一下重新展开
- 回复下面列出这一轮改了哪些文件、各增删多少行，点「审阅」只看这一轮的 diff
- 输入框右下角的圆环显示上下文窗口用了多少，用到 80% 变黄、95% 变红；点开看具体用量
- 对话左侧每个问题有一根短横条，鼠标停上去显示问题和回答的开头，点一下跳到那里

**审批**

- Claude 要执行需要许可的操作时，对话里会出现审批卡片，可以选「允许本次」「始终允许」（本任务内的同一工具）或「拒绝」
- Codex 没有审批卡片，由它自己的沙箱模式（只读 / 工作区可写 / 完全访问）限制权限

**审阅与回退**

- 审阅面板显示带行号和语法着色的 diff，旁边是可筛选的文件树
- 三种对比范围：未提交、分支改动（相对主分支）、上一轮改动；从对话里点「审阅」还可以看指定某一轮的改动
- 每一轮开始前自动创建 Git 检查点，可以把文件和对话一起回退到任意一轮之前，Agent 也不再记得回退掉的内容
- 「详情」页提供恢复命令，可以在终端里接着同一个任务继续

**隔离**

- 新建任务时可以打开「独立 Worktree」，让 Agent 在单独的目录和 `agent-orch/…` 分支上工作，不碰你正在用的工作区

**外观**

- 浅色、深色或跟随系统；可以设置背景图片并调节浓度

## 安装

需要：

- macOS（打包脚本只支持 macOS；代码里有其他平台的分支，但没有提供打包方式）
- Rust 1.95 或更高版本，以及 Xcode Command Line Tools
- Git
- 至少一个已登录的 Agent CLI，并且在 `PATH` 里能找到：`claude` 或 `codex`

构建并打开应用：

```bash
scripts/build-app.sh --open
```

产物是 `dist/Agent Orch.app`，可以拖进「应用程序」。应用只做了本机签名（ad-hoc），没有经过 Apple 公证，适合自己构建自己用。

## 使用

1. 点「打开文件夹…」添加一个项目。检查点、diff 和 Worktree 需要它是 Git 仓库，其余功能不要求。
2. 选择模型、推理强度和访问模式，需要隔离时打开「独立 Worktree」。
3. 描述任务，按 Enter 开始。

| 快捷键 | 作用 |
| --- | --- |
| `Enter` | 发送；任务运行时加入队列 |
| `⌘Enter` | 打断当前这一轮并发送 |
| `Shift+Enter` | 换行 |
| `Esc` | 停止当前这一轮 |
| `/` | 在输入框开头输入，打开指令菜单：`↑` `↓` 移动，`Enter` 或 `Tab` 选中，`Esc` 收起 |
| `⌘N` | 新建任务 |
| `⌘L` | 聚焦输入框 |
| `⌘U` | 打开或收起上下文窗口用量 |
| `⌘,` | 打开设置 |
| `⌘W` | 隐藏窗口，任务继续运行 |
| `⌘Q` | 退出应用，daemon 继续在后台运行 |

### 注意事项

- **回退会影响整个工作目录。** 那一轮之后的所有改动都会撤销，包括你自己手动改的。回退前的文件会先存成 Git 快照，可以这样找回：

  ```bash
  git for-each-ref refs/agent-orch/backups/            # 列出快照
  git restore --source=<快照引用> --worktree -- .       # 恢复其中的文件
  ```

  被 `.gitignore` 忽略的文件不会被删除，包括后来才加进去的。如果它在检查点里就有，会恢复成当时的内容，现在的内容存进快照。里面有独立 Git 仓库、快照存不下的，会拒绝回退，什么都不改。Git 不记录空文件夹，后来新建的空文件夹会留着。

- **回退后 Agent 换了一个会话。** 做法是把 Claude Code 或 Codex 自己的会话记录截到那一轮之前，另存成新会话，原来的会话文件不动。会话记录已经不在时（比如被 CLI 清理了），Agent 会从新会话开始，不记得前面的对话；记录读不了时，它会仍然记得回退掉的对话。两种情况界面上都会说明。Claude Code 的待办清单和子 Agent 是另外存的，不会带到新会话里，回退后不能接着用。

- **移除使用了独立 Worktree 的任务（或它所在的项目），会连同那个目录一起删除。** 没提交的改动会先存成 Git 快照，存不下来就不会移除；已提交的内容保留在分支上。被 `.gitignore` 忽略的文件不会保留。快照可以在项目目录里取出到一个新目录查看：

  ```bash
  git for-each-ref refs/agent-orch/backups/            # 结尾是任务 id 的前 8 位
  git worktree add ../recovered <快照引用>
  ```

- **Worktree 从最近一次提交创建**，不包含项目里还没提交的改动。

## 架构

```text
┌───────────────┐   WebSocket（127.0.0.1）  ┌───────────────┐   子进程   ┌────────────┐
│ agent-desktop │ ◄──────────────────────► │ agent-daemon  │ ─────────► │ claude     │
│ GPUI 界面      │      JSON，Token 鉴权     │ 调度 / 审批    │            │ codex      │
└───────────────┘                          │ Git / SQLite  │            └────────────┘
                                           └───────────────┘
```

| Crate | 职责 |
| --- | --- |
| `crates/protocol` | 客户端与 daemon 共用的数据模型、RPC 和事件定义 |
| `crates/daemon` | 常驻服务：运行 Agent、排队与审批、Git 检查点和 diff、持久化 |
| `crates/client` | 连接库：自动拉起 daemon、心跳、断线重连、替换旧版 daemon |
| `crates/desktop` | 桌面界面 |

- daemon 只监听本机地址。每个事件先写入 SQLite 并分配递增序号再广播，客户端断线重连后按序号补齐。
- 应用升级后会自动换掉旧版 daemon；如果它还有任务在运行，就等任务结束后的下次启动再换。
- 要接入新的 Agent，实现 `crates/daemon/src/adapters.rs` 里的 `AgentAdapter`，并在 `runner.rs` 中注册。

### 数据与配置

数据默认存放在 `~/.agent-orch`：

| 路径 | 内容 |
| --- | --- |
| `state.db` | 项目、任务和对话记录 |
| `daemon.token` | 本机连接用的 Token |
| `worktrees/` | 独立 Worktree |
| `attachments/` | 粘贴的图片 |
| `desktop-settings.json`、`backgrounds/` | 外观设置、收藏的模型和背景图片 |

| 环境变量 | 作用 | 默认值 |
| --- | --- | --- |
| `AGENT_DAEMON_DIR` | 数据目录 | `~/.agent-orch` |
| `AGENT_DAEMON_PORT` | daemon 端口 | `17890` |
| `RUST_LOG` | 日志级别 | `info` |

## 开发

```bash
cargo build                    # 桌面端会在自己旁边找 agent-daemon，所以要先构建整个工作区
cargo run -p agent-desktop
cargo test --workspace
```

开发版默认与已安装的应用共用数据目录和端口，启动时还会把后台的 daemon 换成开发版。想互不影响，就给开发版单独指定一套：

```bash
AGENT_DAEMON_DIR=/tmp/agent-orch-dev AGENT_DAEMON_PORT=17891 cargo run -p agent-desktop
```

`scripts/build-app.sh --debug` 可以用 debug 构建快速检查打包流程。应用图标取自 `crates/desktop/assets/app-icon.png`，替换后重新打包即可。

## 许可证

[Apache License 2.0](LICENSE)。文件类型图标来自 [Simple Icons](https://simpleicons.org)（CC0 1.0），各图标的商标归其所有者所有。
