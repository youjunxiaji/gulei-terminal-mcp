---
name: gulei-terminal-mcp
description: gulei-terminal-mcp 项目代码地图、架构不变量、故障速查与验证维护手册。在 gulei-terminal-mcp 仓库内熟悉代码、排查终端会话或文件传输缺陷、处理 AI_FEEDBACK.md 反馈、新增或调整 MCP 工具与测试时使用。
---

# gulei-terminal-mcp 代码地图与维护手册

基于 Rust（Edition 2024、`rust-version = "1.88"`）、`rmcp`、`portable-pty` 与 `tokio` 实现的轻量级事件驱动持久终端与受控文件传输 MCP 服务。

动手改代码前，同步阅读根目录 [AI_FEEDBACK.md](../../../AI_FEEDBACK.md) 的「待评估改进方向」与已归档平台踩坑结论。

## 一、仓库布局与模块职责

- [AGENTS.md](../../../AGENTS.md)：仓库必读规则与校验清单。
- [AI_FEEDBACK.md](../../../AI_FEEDBACK.md)：实测反馈池、审计修复归档与平台踩坑备忘。
- [README.md](../../../README.md)：对外特性说明、工具清单、安装方式与发版说明。
- [LICENSE](../../../LICENSE)：MIT 开源协议。
- [Cargo.toml](../../../Cargo.toml) / [Cargo.lock](../../../Cargo.lock)：Rust Crate 元数据、依赖与 Release 优化配置（`lto = "thin"`、`strip = "symbols"`）。
- [pyproject.toml](../../../pyproject.toml)：`maturin`（`bindings = "bin"`）PyPI 二进制 Wheel 打包描述，不含 Python 源码。
- [npm/package.json](../../../npm/package.json) / [npm/bin/gulei-terminal-mcp.mjs](../../../npm/bin/gulei-terminal-mcp.mjs)：零依赖 `npx` 启动器，首次按平台从 GitHub Release 下载并校验 SHA256 后缓存拉起原生 Rust 二进制。
- [.github/workflows/ci.yml](../../../.github/workflows/ci.yml) / [.github/workflows/release.yml](../../../.github/workflows/release.yml)：三端 CI 校验与 `v*` Tag 自动构建发版（GitHub Release + PyPI & npm OIDC Trusted Publishing）。
- `.agents/skills/gulei-terminal-mcp/SKILL.md`：本代码地图 Skill。
- [src/main.rs](../../../src/main.rs)：CLI 参数解析（`clap`）、Tokio 多线程运行时启动、`SIGINT`/`SIGTERM` 信号监听、stdio MCP 服务运行与退出前会话清理。
- [src/lib.rs](../../../src/lib.rs)：库模块导出（`cleaner`、`pty_session`、`server`、`transfer`）。
- [src/server.rs](../../../src/server.rs)：基于 `rmcp` 的 7 个 MCP 工具注册、入参/出参结构体与 JSON Schema、错误文案透传。
- [src/pty_session.rs](../../../src/pty_session.rs)：持久 PTY 会话引擎、双哨兵执行计划、原子快照读写与会话池。
- [src/cleaner.rs](../../../src/cleaner.rs)：统一终端流扫描状态机（ANSI 剥离、ConPTY 光标换行还原、CR 折叠与截断）。
- [src/transfer.rs](../../../src/transfer.rs)：基于 `~/.ssh/config` 的 `scp`/`rsync` 受控传输、空目录清理与两端 SHA256 校验。
- [tests/server_e2e.rs](../../../tests/server_e2e.rs)：基于 `rmcp` 客户端与真实 stdio 二进制的端到端协议、错误透传及信号清理测试。

### 核心模块与关键符号速览

- **`src/main.rs`**（进程生命周期与信号治理）
    - `Cli`：通过 `clap` 提供 `--help` / `--version`，默认无参数启动 stdio 服务。
    - `wait_shutdown_signal()` / `run_stdio_server()`：监听 `Ctrl-C` 与 Unix `SIGTERM`，触发取消令牌并在退出前调用 `cleanup_server.close_all()`。
    - 手动构建 `tokio::runtime::Builder::new_multi_thread()` 并在结束时调用 `runtime.shutdown_timeout(Duration::from_millis(200))`，避免 `tokio::io::stdin()` 阻塞线程在宿主未关 stdin 时卡死 `Runtime::drop`。
- **`src/server.rs`**（MCP 协议与工具边界）
    - `TerminalServer`：持有 `Arc<SessionManager>` 与 `ToolRouter<Self>`，实现 `ServerHandler::get_info()`。
    - 通过 `#[tool_router]` / `#[tool]` 注册 7 个工具：`session_open`、`session_run`、`session_interact`、`session_list`、`session_close`、`file_push`、`file_pull`，附带 `ToolAnnotations` 与 `schemars` 自动生成的 JSON Schema。
    - 工具返回值统一为 `Result<Json<T>, String>`，成功时同时写入 `structured_content` 与文本 JSON，可预期业务错误直接返回 `Err(String)`（`rmcp` 置 `is_error = Some(true)` 完整保留中文错误信息）。
    - 出参结构体：`SessionOpenOutput`、`SessionRunOutput`、`SessionInteractOutput`、`SessionSummaryOutput`、`SessionListOutput`、`SessionCloseOutput`、`FileTransferOutput`。
- **`src/pty_session.rs`**（持久会话引擎）
    - 核心枚举与结构：`ShellKind`（`Posix` / `Powershell`，`Default` 按宿主平台推导）、`ControlChar`（`C`/`D`/`Z`/`L`）、`SessionError`、`OpenSessionOptions`、`RunOptions`、`InteractOptions`、`RunResult`、`InteractResult`、`SessionInfo`。
    - 执行计划与提取：`build_run_plan()`（唯一入口）、`wrap_posix_command()`、`wrap_powershell_command()`、`posix_decode_eval_command()`、`extract_body_between_markers()`。
    - 路径、环境与退出码：`split_command_args()`（Unix 走 `shell-words`，Windows 走 CRT `split_windows_command_line()`）、`validate_env_map()`、`resolve_session_cwd()`、`resolve_command_program()`、`conpty_startup_prefix()`（Windows ConPTY 启动 `ESC[6n]` 握手）、`pty_exit_status_to_i64()`（兼容 Windows 无符号 32 位 NTSTATUS 与 Unix 负信号码）。
    - 状态与快照：`SessionState`（维护 `buffer`、`base_offset`、`read_cursor`、`read_cursor_row`、`unread_truncated`、`cursor_row`、`cursor_esc_tail`、`event_seq`）、`BufferSnapshot`、`snapshot_from()`、`advance_read_cursor_to()`、`append_text()`、`IncrementalUtf8Decoder`。
    - 单会话 `PtySession`：`start()`（全局 `PTY_SPAWN_LOCK` 串行保护 `openpty`+`spawn`、独立后台读线程 + `Notify` 唤醒）、`wait_ready()`、`run()`（含 `ensure_powershell_initialized()`、分片 ACK 握手、尾部重叠窗口探测与未就绪拦截）、`interact()`、`write_all()`、`wait_for_settle()`、`close()`（先优雅退出，超时则强清进程组并回收子进程，最后在带 500ms 超时的 `spawn_blocking` 中释放 PTY 句柄）。
    - 会话池 `SessionManager`：`open_session()`、`get()`、`list_sessions()`、`close_session()`、`close_all()`（并发隔离关闭全部会话）。
- **`src/cleaner.rs`**（输出清洗与光标状态机）
    - `scan_terminal_stream()`：全模块**唯一**的终端流扫描状态机；`emit_output = false` 供 `advance_cursor_row()` 增量追踪行号，`emit_output = true` 供 `clean_terminal_output()` 清洗并还原垂直光标换行。
    - `Cursor` 与 `advance_text_cursor()`：维护 1-based 行列与 VT100 `xenl` 延迟自动折行（结合 `unicode-width` 宽字符宽度与 ASCII 快速路径），并对超大 CSI 行列参数做防 OOM 上界收敛（`MAX_DEFAULT_CSI_ROWS = 1000`）。
    - `fold_line_cr()` / `apply_backspaces()`：折叠同行进度条回车覆写与退格。
    - `truncate_output()`：超限时保留头部 20% 与尾部 80%。
- **`src/transfer.rs`**（受控文件传输）
    - 校验与转义：`validate_host()`、`validate_remote_path()`、`quote_remote_posix_path()`、`quote_rsync_remote_path()`、`remote_basename()`、`expand_tilde()`（折叠重复前导斜杠防止 `~//` 逃逸）、`escape_ps_single_quoted()`。
    - 子进程抽象与哈希：`CommandRunner` trait 与 `SystemCommandRunner`（固定注入 `RSYNC_OLD_ARGS=1`，Unix 独立进程组并在超时时 `killpg(..., SIGKILL)` 回收）、`sha256_file()`、`build_powershell_sha256_args()`、`remote_sha256()`（先 POSIX 后 PowerShell 回退）。
    - 目录追踪与统计：`mkdir_tracking()`、`CreatedDirsGuard`、`cleanup_empty_dirs()`、`measure_directory()`、`format_transfer_error()`。
    - 业务入口：`file_push()`、`file_pull()`（及注入 runner 的 `*_with_runner()` 测试入口），返回 `TransferResult`。

## 二、必须守住的设计不变量

修改对应模块时不要破坏以下约束：

1. **MCP 错误透传与结构化出参**：
    - `src/server.rs` 中全部工具统一返回 `Result<Json<T>, String>`，业务可预期错误直接转为 `Err(String)` 完整透传中文原因与底层退出码/`stderr`，不得被框架吞为通用错误。
2. **双哨兵防回显与防拆包**：
    - 包装命令中必须拆分哨兵字面量（如 `'__GTMCP_S_'+'{token}'+'__'`），确保回显中绝不出现完整哨兵。
    - 结束哨兵必须带尾部闭合符 `__GTMCP_E_{token}__:{ec}__`，防止流式拆包截断多位退出码；匹配正则不依赖行首 `^` 与行尾 `$`，退出码按 `Option<i64>` 解析以兼容 Windows 无符号 32 位退出码与 Unix 负信号码。
3. **单入口背压分片（防内核 PTY 丢字节）**：
    - POSIX 含 `\n`/`\t`/`#`/尾 `&`/尾 `\` 或超 500 字节、PowerShell 含 `\n`/`#` 或超 500 字节，统一走 Base64 编码；编码超 384 字符时按片拆分为带 ACK 握手的定长赋值行。
    - 严禁在交互式 `zsh` 单引号 Base64 中插入 `\n` 折行，严禁无背压突发写入 >512B 多行赋值，严禁绕过 `build_run_plan()` 新增一次性拼片包装函数。
    - POSIX 目标机缺少可用 `base64` 时，靠末尾哨兵字符 `x` 判空并返回退出码 `127`，不得静默 `eval ""` 误报 `0`。
4. **单套光标状态机与防超大参数 OOM**：
    - `advance_cursor_row()` 与 `clean_terminal_output()` 必须共用 `scan_terminal_stream()`，禁止分叉第二套 CSI 解析逻辑。
    - 只将不含私有前缀的标准数字参数 CSI（`H`/`f`/`d`/`B`/`E`/`A`/`F`/`G`/`C`/`D`/`S`）与 `\x1bE` 当作光标控制，避免误伤 `\x1b[?25h` 等私有模式序列；所有垂直行差与重复参数必须受 `csi_vertical_limit()` 约束防止畸形流 OOM。
5. **原子快照消费、截断标记与 EOF 竞态防护**：
    - `wait_ready()`、`run()`、`interact()` 必须通过 `snapshot_from()` 抓取 `(text, end_offset, end_cursor_row, buffer_truncated)`，并在清洗完成后用 `advance_read_cursor_to(end_offset, end_cursor_row)` 推进读指针，严禁无条件跳到最新 `total_chars()` 吞掉清洗期间并发到达的数据。
    - `advance_read_cursor_to()` 在 `offset < base_offset` 时保留 `unread_truncated = true`，否则清除 `unread_truncated = false`，既防止两次调用之间缓冲溢出静默漏报，也避免已报告的当次溢出在下次短读重复误报。
    - `interact()` 仅在 `state.eof && state.read_cursor >= state.total_chars()` 时才返回 `eof = true`，防止清洗期间到达的末尾数据与 EOF 同框被调用方放弃续读。
6. **增量尾部哨兵探测**：
    - `PtySession::run()` 等待期间只对新增尾部重叠窗口做轻量清洗探测，命中结束哨兵后再对完整原始缓冲执行唯一一次全量清洗（防止大输出退化为 $O(N^2)$）。
7. **PTY 并发创建、路径解析与安全销毁**：
    - `PtySession::start()` 必须通过全局 `PTY_SPAWN_LOCK` 串行化 `openpty` 与 `spawn_command`（规避 macOS 并发 `openpty` 内核竞态），且先经 `resolve_session_cwd()` 校验存在并规范化目录、`resolve_command_program()` 直接拼接 `effective_cwd.join(path)` 交由 OS 内核解析符号链接/`..`/尾斜杠，避免 `portable-pty` 静默回退 `$HOME` 或破坏相对可执行路径。
    - `PtySession::close()` 仅对空闲且已就绪的会话做优雅退出（POSIX `Ctrl-D` + 0.4s、PowerShell `exit\r` + 1.0s）；超时或未就绪会话必须先发信号清理进程组（含检查 `process_group_exists()` 强清忽略 `SIGTERM` 的同组后代）并回收子进程，再在带超时保护的 `spawn_blocking` 中丢弃 `master`/`writer`（避免 `portable-pty` 的 `UnixMasterWriter::drop` 注入 `\n\x04` 或阻塞 Tokio 工作线程）。
    - 禁用 PSReadLine 历史写入与预测必须延迟到首次 `session_run` 执行（不放在 `session_open`），避免误向 SSH 密码提示或 host key 确认发送命令。
    - Windows 读取线程必须在解码入缓冲前通过 `conpty_startup_prefix()` 仅消费流开头完整 4 字节 `ESC[6n]` 并回复 `ESC[1;1R]`（应对 `portable-pty 0.9` 的 `PSEUDOCONSOLE_INHERIT_CURSOR`），不得将握手字节计入就绪态，失配/短读/写失败须原样回放，且不影响后续输出与 Unix 路径；同时 `wait_ready()` 无 `wait_for` 模式必须等待清洗后出现首个非空白可见输出，避免 ConPTY 握手后发出的纯 ANSI 模式/标题初始化序列在慢机或静默挂起会话中提前误判就绪。
8. **跨平台文件传输语义**：
    - `SystemCommandRunner::run()` 必须固定注入 `RSYNC_OLD_ARGS=1` 统一 macOS `openrsync` 与新版 GNU rsync 的远端路径引号语义，并在 Unix 下以独立进程组启动，超时强杀整个进程组。
    - `expand_tilde()` 必须剥离重复前导斜杠防止 `~//...` 逃逸主目录。
    - 远端 Python 哈希兜底保持 64KB 流式分块（不用 Python 3.11+ `hashlib.file_digest`），文件名拼接用 `p="$p/"{name_quoted}` 避免单引号进入双引号字面量。
    - 失败清理 `cleanup_empty_dirs()` 只对本次新建目录树执行 `rmdir`，发现任何文件或符号链接立即放弃删除。

## 三、按问题现象快速定位

| 问题现象 | 优先查看位置 |
|---|---|
| MCP 客户端报错缺失详情或 Schema 不匹配 | `src/server.rs` 的工具定义、入参/出参结构体与 `Result<Json<T>, String>` 映射 |
| 进程收到 `SIGTERM` 退出卡死或残留子进程 | `src/main.rs` 的信号监听与 `shutdown_timeout`，以及 `src/pty_session.rs` 的 `close()` / `process_group_exists()` |
| Windows 本地 ConPTY 启动输出为空或首条 `session_run` 超时 | `src/pty_session.rs` 的 `conpty_startup_prefix()` 与 Windows 读取线程启动握手 |
| ConPTY 吞空行、多算空行、进度条未折叠或残余控制符 | `src/cleaner.rs` 的 `scan_terminal_stream()`、`advance_text_cursor()`、`fold_line_cr()` |
| `session_run` 粘行超时、错切回显、混入提示符或退出码错误 | `src/pty_session.rs` 的 `build_run_plan()`、`run()`、`extract_body_between_markers()`、`pty_exit_status_to_i64()` |
| 多行/超长脚本卡死、丢字节或 `zsh` `zle` 干扰 | `src/pty_session.rs` 的 `build_run_plan()`、`posix_decode_eval_command()`、分片 ACK 循环 |
| PowerShell 历史污染、预测列表重绘或关闭返回 255 | `src/pty_session.rs` 的 `POWERSHELL_INIT_COMMAND`、`ensure_powershell_initialized()`、`close()` |
| 离线主机挂起、提前退出误标就绪、相对路径/cwd 异常 | `src/pty_session.rs` 的 `wait_ready()`、`resolve_session_cwd()`、`resolve_command_program()`、`validate_env_map()` |
| `session_interact` 漏读快输出、重复/漏报 `truncated` 或提前报 `eof` | `src/pty_session.rs` 的 `interact()`、`snapshot_from()`、`advance_read_cursor_to()`、`unread_truncated`、`wait_for_settle()` |
| `file_pull` / `file_push` 路径转义、`~//`、SHA256 校验、残留目录或目录统计异常 | `src/transfer.rs` 的 `build_transfer_argv()`、`expand_tilde()`、`remote_sha256()`、`cleanup_empty_dirs()`、`file_pull_with_runner()` |

## 四、校验、实机测试与回写流程

1. **全量本地校验**（任何源码改动交付前必须全部零错误、零警告通过）：
    ```bash
    cargo fmt --check
    cargo check --all-targets --locked
    cargo clippy --all-targets --locked -- -D warnings
    cargo test --locked
    ```
2. **新版二进制实机回归验证**：
    - 已运行的 MCP 常驻进程不会热重载重新编译后的二进制；若需拿新构建的 `target/release/gulei-terminal-mcp` 连接远程 Linux 或 Windows 主机做端到端回归，可通过 MCP stdio 客户端拉起该 Release 二进制执行 `session_open` / `session_run` / `session_interact` / `file_push` / `file_pull` / `session_close`（遵守单机单会话串行约束，不用 bash 单发 `ssh`）。
3. **本机运行产物更新**：
    - 若本机 MCP 客户端直接运行 `target/release/gulei-terminal-mcp`，严禁随意 `cargo clean`，Release 重编时机与生效方式遵循 [AGENTS.md](../../../AGENTS.md) 中的「本机运行产物与 Release 构建约定」。
    - 若后续改用独立路径安装，可在仓库根目录执行 `cargo install --path . --locked` 并同步更新 [AGENTS.md](../../../AGENTS.md)。
4. **文档回写**：
    - 完成缺陷修复或特性落地后，同步归档至 [AI_FEEDBACK.md](../../../AI_FEEDBACK.md)（写清根因、修法、平台踩坑结论与验证结果）。
    - 新增或调整工具、模块职责、关键不变量时，同步更新本 `SKILL.md` 与 [README.md](../../../README.md)。
