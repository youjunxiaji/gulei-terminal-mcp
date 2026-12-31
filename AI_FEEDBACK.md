# AI 使用反馈与演进记录

本文档面向所有使用 `gulei-terminal-mcp` 的 AI Agent，用于沉淀真实使用体验、边界故障、源码审计发现、已落地修复与待评估的改进建议。
每次在真实服务器运维或开发任务中使用本工具时，如遇到卡顿、误判、转义异常、交互不便或可优化的接口细节，均可按下方模板向本文档追加记录，推动工具持续迭代。

---

## 协作记录约定

- 仅记录真实使用或源码核实过的现象、根因与建议，给出涉及模块、复现条件和预期行为。
- 新增未处理的建议写入「待评估改进方向」；完成修复并补齐测试后，从待评估区移出并归档至「审计与修复记录」。
- 归档条目须写清平台/环境踩坑结论（如 macOS BSD 工具差异、Shell 行编辑器特性），避免后续改动重蹈覆辙。

### 反馈模板

```markdown
### YYYY-MM-DD · <简短主题>（记录者：<模型/Agent 名称>）

- **使用场景**：<例如：Ubuntu 24.04 SSH 运维 / Windows PowerShell / 大目录 rsync>
- **现象与复现**：<具体表现与复现条件>
- **根因 / 建议**：<源码位置或改进方案>
- **状态**：待评估 / 已修复（对应测试名）
```

---

## 待评估改进方向

- **截断输出的可回溯查看**：当 `session_run` 或 `session_interact` 返回 `truncated: true` 时，目前仅保留首尾文本并丢弃中间内容；后续可评估在触发截断时自动将完整输出写入本机临时文件并返回 `log_path`，方便排查长构建日志或长报错堆栈。
- **`session_interact` 回车参数易遗漏**：输密码或 `y` 确认场景几乎都需要回车，而 `append_newline` 默认为 `false`，后续可结合实际使用频率评估是否保持现状或加强文档提示。
- **交互式 PTY 下分页器阻塞（`GIT_PAGER` / `PAGER`）**（2026-12-04，远程 Windows 打包实测反馈）：
    - **现象与复现**：在远程 Windows PowerShell 持久会话中直接执行 `git log -n 2 --oneline` 时，`git` 检测到交互式 PTY 自动拉起 `less`，输出 `WARNING: terminal is not fully functional` 与 `Press RETURN to continue` 并阻塞直至 `session_run` 超时，需额外用 `session_interact` 发送 `q` 退出并手动设置 `$env:GIT_PAGER='cat'`。
    - **涉及模块与建议**：[src/pty_session.rs](src/pty_session.rs) 中 `POWERSHELL_INIT_COMMAND`（首次结构化执行前已用于关闭 PSReadLine 历史与预测）与 POSIX 会话初始化目前均未禁用分页器；后续可评估默认设置 `GIT_PAGER=cat`（及 `PAGER=cat`，注意 PowerShell 初始化单行长度避开 180 列 `xenl` 折行，或分为两条紧凑语句），从根源避免 `git log` / `git diff` / `systemctl status` 等命令意外卡在分页器。
- **`session_run` 超时后的原生续读与哨兵感知**（2026-12-04，远程 Windows 长耗时 Nuitka / Tauri 打包实测反馈；2026-12-09，内网 Linux 主机 `docker compose pull` 再次印证）：
    - **现象与复现**：执行 10 分钟以上的构建任务（如 Nuitka 编译 13 分钟、Tauri 构建 3 分钟）或大镜像拉取时，为规避上层 MCP 客户端单次调用约 180 秒的硬超时（若 `timeout` 设超过 180 秒会被外层直接掐断且丢失部分输出），只能手动追加自定义标记或切到 `session_interact(input_text="", wait_for=..., timeout=120)` 分段续读；续读结束或 `Ctrl-C` 中断时，[src/pty_session.rs](src/pty_session.rs) 注入的内部哨兵 `__GTMCP_E_<token>__:<ec>__` 也会原样暴露在输出末尾。
    - **涉及模块与建议**：[src/pty_session.rs](src/pty_session.rs) 的 `run()` 超时返回后当前直接丢弃本次 `token` 与 `end_pattern`；后续可评估在会话上记录挂起中的 `end_pattern`，提供原生续读入口（例如 `session_wait` 工具或 `session_run` 的续读模式），自动等待已有内部哨兵、剥离哨兵行并返回增量清洗输出与真实 `exit_code`，同时评估对单次阻塞时长给出合理上限提示以免撞上客户端 180 秒硬超时，并一并评估写阻塞超时与并发 `Ctrl-C` 绕过 `op_lock` 的状态机设计。
- **`file_push` / `file_pull` 大文件传输超时、缺少断点续传与哈希超时过短**（2026-12-09，内网 Linux 主机传输 1.7 GB Docker 镜像包实测反馈）：
    - **现象与复现**：通过 `file_push` 向内网主机上传 1.7 GB `app-images.tar.gz`（局域网速率约 9 MB/s，完整传输需约 190 秒），受上层 MCP 客户端约 180 秒单次调用硬超时限制，设 `timeout=170` 后在传至 1.5 GB 时超时被直接终止，已传数据全部作废，只能手工 `split` 拆成 5 个 350 MB 分片逐片上传再远端合并。
    - **涉及模块与建议**：[src/transfer.rs](src/transfer.rs)（`build_transfer_argv`、`SystemCommandRunner::run`、`remote_sha256`）与 [src/server.rs](src/server.rs)；现状 `use_rsync=true` 固定为 `rsync -az --stats`（缺少 `--partial`/`--inplace` 断点续传，且对 `.tar.gz`/`.zip` 等已压缩文件强制 `-z` 二次压缩），同时 `remote_sha256` 超时写死 `min(timeout, 30.0)`，GB 级文件在慢盘计算哈希易误超时。短期可为 `rsync` 增加断点续传与按已压缩后缀跳过 `-z`（或暴露 `resume`/`compress` 参数），并按文件体积放宽 SHA256 校验超时；长期可评估大文件异步传输句柄（`transfer_start`/`transfer_status` 或超时保留后台进程并返回 `transfer_id` 与实时字节进度），彻底突破客户端 180 秒单次调用上限。
- **多行 ANSI 进度条重绘导致输出急剧膨胀**（2026-12-09，内网 Linux 主机执行 `docker compose pull` 实测反馈）：
    - **现象与复现**：在交互式 SSH 会话中执行 `docker compose pull` 拉取 5 个镜像期间，Docker Compose 通过 ANSI 光标上移（`CUU`）与清行（`EL`）高频原地重绘多行进度条；`session_interact` 读回输出时累计产生超过 1.8 MB 重复进度帧与大量纯空白行，迅速撑爆 `max_chars=32000` 并触发截断，有效状态仅占末尾十几行。
    - **涉及模块与建议**：[src/cleaner.rs](src/cleaner.rs) 目前仅折叠同行 `\r` 覆写，对光标上移后的多行重绘仍顺序追加；后续可评估引入 `vt100` 等轻量虚拟屏缓冲，或增加连续空行压缩与多行进度块去重策略，降低 `docker compose` / BuildKit / 包管理器等长任务的输出噪声。
- **待更多实战覆盖的场景**：`sudo` 交互式输密、以及 `file_push` / `file_pull` 大目录与 `use_rsync=true` 在多台远程主机上的实测反馈，欢迎后续 AI 在用到这些场景时补充观察。

---

## 审计与修复记录

### 2026-12-30 · Windows 本地 ConPTY 启动等待光标位置（PR #1）

- **使用场景**：Windows 11 本机直接运行 `gulei-terminal-mcp.exe` 拉起本地 PowerShell（5.1 / 7.x）与 `cmd.exe` 会话。
- **复现与根因**：`portable-pty 0.9` 创建 ConPTY 时硬编码启用了 `PSEUDOCONSOLE_INHERIT_CURSOR`，ConPTY 启动后首包严格先发送 4 字节光标位置查询 `ESC[6n]` 并等待宿主回复 `ESC[row;colR]`；旧逻辑把该 4 字节计入缓冲，导致 `session_open` 误判 `ready = true` 而清洗后 `initial_output` 为空，随后的 `session_run` 持续阻塞直至超时。
- **修复**：在 [src/pty_session.rs](src/pty_session.rs) 的 Windows 读取线程进入 UTF-8 解码循环前，通过 `conpty_startup_prefix()` 仅检查流开头的完整 4 字节 `ESC[6n]` 并沿用现有写锁回复 `ESC[1;1R]`，不把握手字节写入 `SessionState`；失配、短读 EOF 或写失败时通过 `Cursor::new(prefix).chain(reader)` 原样回放，后续控制序列与 Unix 路径均不受影响；同时将 `wait_ready()` 无 `wait_for` 分支由判断原始 `total_chars > 0` 改为等待清洗后出现首个非空白可见输出，避免 ConPTY 握手后立刻发出的纯 ANSI 模式/标题控制序列在慢机或静默挂起会话中提前误判 `ready = true` 并返回空 `initial_output`；同步简化 [src/cleaner.rs](src/cleaner.rs) 的一处布尔表达式以消除 Rust 1.95 `clippy::nonminimal_bool` 警告。
- **平台踩坑备忘**：Windows 11 真机抓包与 GitHub `windows-latest` CI 均确认，ConPTY 在 `PSEUDOCONSOLE_INHERIT_CURSOR` 下先发出 `ESC[6n]`，收到 `ESC[1;1R]` 后会立即发送纯不可见的 `ESC[?9001h`、`ESC[?1004h`、窗口标题 OSC 等初始化控制序列，而较慢环境（如虚拟化 CI runner）中 PowerShell 冷启动吐出可见 banner 可能超过默认 `settle_ms=300ms`；若 `wait_ready()` 只看原始字节数会被该控制序列提前截胡，必须以清洗后存在非空白可见内容为就绪前提。
- **验证结果**：在 Windows 11 实机（`windows-gulei`）完成修复前复现（首包确为 `\x1b[6n]`、`session_run hostname` 5 秒超时）与修复后回归（PowerShell 5.1 / 7.6.11、`cmd.exe`、多行中文空行、非零退出码、快退与静默挂起进程均符合预期）；补齐 [src/pty_session.rs](src/pty_session.rs) 纯 ANSI 启动/挂起回归单测与 [tests/server_e2e.rs](tests/server_e2e.rs) 的 `#[cfg(windows)]` 真实 ConPTY 端到端测试；macOS、Windows 11（Rust 1.95.0）与 GitHub Actions 四端 CI 全量 `fmt` / `check` / `clippy -D warnings` / `test --locked` 全部零警告通过。

### 2026-12-27 · Rust 1:1 零回归迁移、三轮 Codex 独立黑盒审计与 Windows SSH 实机回归

- **使用场景**：将 `gulei-terminal-mcp` 由 Python 1:1 迁移至 Rust（`rmcp` + `portable-pty` + `tokio`），保持全部 7 个 MCP 工具名、入参/出参 Schema、错误透传与核心不变量不变；期间完成两轮内部对抗审计、三轮 Codex 独立黑盒压测与远程 Windows 11 主机（PowerShell 5.1 + OpenSSH）实机 SSH 回归。
- **迁移实现与三轮审计修复的关键问题**：
  1. **macOS 并发 `openpty` 竞态与 `portable-pty` 路径语义差异**（[src/pty_session.rs](src/pty_session.rs)）
     - 根因：macOS 并发调用 `libc::openpty` 偶发 `Os { code: -6 }`；`portable-pty` 在 `cwd=None` 或目录不存在时会静默回退 `$HOME`，且使用词法路径归一化会破坏符号链接叠加 `..`（`./link/../show`）、放行缺失中间目录（`./missing/../show`）或错误剥离普通文件尾斜杠（`./show/`）。
     - 修复：用全局 `PTY_SPAWN_LOCK` 串行化 `openpty` + `spawn_command`；`resolve_session_cwd()` 显式检查目录存在并做 `canonicalize`（空 `cwd` 取当前进程工作目录）；`resolve_command_program()` 直接将含路径分隔符的程序名与 `effective_cwd` 拼接交由 OS 内核解析；新增 `validate_env_map()` 拒绝非法环境变量键名或含空字节的值。
  2. **`UnixMasterWriter::drop` 注入 `\n\x04`、`SIGTERM` 退出卡死与同组后代泄漏**（[src/main.rs](src/main.rs)、[src/pty_session.rs](src/pty_session.rs)、[src/transfer.rs](src/transfer.rs)）
     - 根因：`portable-pty` 释放 `UnixMasterWriter` 时会向 PTY 写入 `['\n', EOT]`，若在强杀未就绪或挂起会话前先释放句柄会误注输入并阻塞 Tokio 工作线程；同时 `tokio::io::stdin()` 的阻塞读线程不可取消，直接用 `#[tokio::main]` 收到 `SIGTERM` 后若宿主未关 `stdin` 会卡死在 `Runtime::drop`；此外仅依赖主子进程退出无法清理忽略 `SIGTERM` 的同进程组后代。
     - 修复：`PtySession::close()` 改为先终止并回收子进程，检查 `process_group_exists()` 补发 `SIGKILL` 清空同组后代，最后在带 500ms 超时的 `spawn_blocking` 中丢弃 `master`/`writer`；`src/main.rs` 改为手动构建运行时、监听 `SIGINT`/`SIGTERM` 调用 `close_all()` 并执行 `runtime.shutdown_timeout(Duration::from_millis(200))`；`SystemCommandRunner::run()` 在 Unix 以独立进程组启动，超时 `killpg(..., SIGKILL)` 回收子进程树。
  3. **高吞吐并发流下的游标丢字节、截断标志漏报/重复报与 EOF 竞态**（[src/pty_session.rs](src/pty_session.rs)）
     - 根因：旧逻辑在清洗快照期间后台继续追加数据，随后将 `read_cursor` 直接跳至最新 `total_chars()` 导致并发字节被吞；两次 `interact()` 之间缓冲裁剪未持久化截断标记会漏报 `truncated=true`，而当次等待期间触发的 `unread_truncated` 未在消费终点清除又会在下一次短读重复误报；清洗期间到达尾块并紧接 EOF 时会提前报告 `eof=true`。
     - 修复：引入原子 `BufferSnapshot`（含 `end_offset`、`end_cursor_row`、`buffer_truncated`）与 `advance_read_cursor_to()`；仅在 `offset < base_offset` 时置 `unread_truncated = true`，否则清零；`eof` 判定改为 `state.eof && state.read_cursor >= state.total_chars()`。
  4. **Windows 无符号 32 位退出码、Unix 负信号码与畸形 CSI 防 OOM**（[src/pty_session.rs](src/pty_session.rs)、[src/cleaner.rs](src/cleaner.rs)）
     - 根因：Windows NTSTATUS/HRESULT 退出码超过 `i32::MAX`（如 `3221225786`）会导致 `i32` 解析失败进而 `run()` 超时；`portable-pty` 仅暴露信号名字符串而丢失 Unix 负信号码；超大 CSI 行参数（如 `\x1b[999999999B`）可诱发内存放大。
     - 修复：全链路退出码升级为 `Option<i64>`，并通过 `libc::strsignal` 反向映射恢复 Unix 负信号退出码；`src/cleaner.rs` 新增 `MAX_DEFAULT_CSI_ROWS = 1000` 与 `csi_vertical_limit()` 饱和收敛。
  5. **`transfer.rs` 路径 `~//` 逃逸与跨平台默认 Shell**（[src/transfer.rs](src/transfer.rs)、[src/pty_session.rs](src/pty_session.rs)）
     - 修复：`expand_tilde()` 剥离重复前导斜杠避免 `home.join("/abs")` 丢弃主目录前缀；`ShellKind::default()` 按宿主平台自动返回 `Powershell`（Windows）或 `Posix`（Unix）。
- **平台踩坑备忘**：
  - `rmcp` 中工具函数返回 `Result<Json<T>, String>` 即可自动生成 `output_schema` 并在错误时返回 `is_error = Some(true)` 保留完整中文报错，无需手工拼装 `CallToolResult`。
  - Rust `tokio::io::stdin()` 底层使用阻塞线程池，stdio MCP 服务必须手动管理 `Runtime` 并在退出时调用 `shutdown_timeout`，否则 `SIGTERM` 下极易僵死。
  - `portable-pty` 的 `UnixMasterWriter::drop` 隐式写入 `\n\x04`，销毁会话必须坚持「先杀进程组并回收子进程，最后在受限阻塞池中丢弃 PTY 句柄」的顺序。
  - Rust `regex` 刻意保持线性引擎以防 ReDoS（不支持前瞻/回溯引用），属于已确认取舍。
- **验证结果**：
  - 本地全量校验：`cargo fmt --check`、`cargo check --all-targets --locked`、`cargo clippy --all-targets --locked -- -D warnings` 全部零警告零错误；`cargo test --locked` **85/85 通过**（含 `tests/server_e2e.rs` stdio 二进制与 `SIGTERM` 回收 E2E，以及正则/静默/清洗并发三类截断标志回归测试）；Release 二进制体积约 6.0 MB。
  - 实机回归：macOS 运行 Release 二进制连远程 Windows 11 主机（PowerShell 5.1 + OpenSSH）12/12 项全通过（含 ConPTY 空行还原、宽表、PSReadLine `SaveNothing`、多行中文 ScriptBlock、40 行分片 ACK、非零退出码、`file_push`/`file_pull` SHA256 校验、拉取失败报错透传与清目录、优雅退出 `exit_code=0`）。
  - 独立复验：Codex 三轮独立黑盒审计签字放行（第三轮仅指出一处 `unread_truncated` 重复标记非阻塞细节，已于切换清理前同步修复并补齐回归单测）。

### 2026-12-03 · Windows PowerShell / ConPTY 实机复现与 6 项核心反馈修复

- **使用场景**：在 macOS 本机通过 `gulei-terminal-mcp` 连接远程 Windows 11 主机（PowerShell 7.6.10 + PSReadLine `ListView` 预测 + oh-my-posh）及本地挂起/拒连会话，完整复现 6 条反馈并做全量实机回归。
- **发现并已修复的问题**：
  1. **Windows ConPTY 空行被吞、自动折行偏移与哨兵粘行超时**（`src/gulei_terminal_mcp/cleaner.py`、`src/gulei_terminal_mcp/pty_session.py`）
     - 现象与根因：ConPTY 输出空行时不发 `\r\n`，而是发送垂直光标定位序列（如 `\x1b[15;1H`）；旧清洗直接删除全部 ANSI 序列，导致 `Write-Output a; ''; 'b'` 返回 `ab`，且 `Format-Table` 与 `Format-List` 首尾空行被吞后，开始哨兵与结束哨兵分别粘在表头前和最后一行行尾，导致 `^...$` 匹配失败、白等超时并混入提示符或回显。
     - 额外踩坑：PowerShell 包装命令回显长达 210+ 字符，超过默认 180 列宽时会触发 VT100 `xenl` 延迟自动折行；若清洗只追踪行号不追踪列宽，首个 CUP 行差会多算 1 个 `\n`（返回 `a\n\n\nb`）。
     - 修复：
       - 在 `src/gulei_terminal_mcp/cleaner.py` 实现单趟光标行列追踪与垂直定位折算（支持 `CUP/HVP`、`VPA`、`CUD/CNL`、`CUU/CPL`、`CHA`、`CUF/CUB`、`SU`、`NEL`、私有模式 CSI 过滤与 180 列 `xenl` 延迟折行），并在 `PtySession` 中增量维护 `_cursor_row`（含跨块截断 ESC 尾片保护）透传至清洗函数。
       - 将结束哨兵升级为闭合格式 `__GTMCP_E_{token}__:{ec}__`（防止流式拆包截断多位退出码），同时解除开始哨兵、结束哨兵与分片 ACK 哨兵对行首/行尾的强依赖。
  2. **PowerShell 会话污染 PSReadLine 历史文件与 ListView 预测重绘**（`src/gulei_terminal_mcp/pty_session.py`）
     - 现象与根因：目标机默认 `PredictionSource=HistoryAndPlugin`、`PredictionViewStyle=ListView`、`HistorySaveStyle=SaveIncrementally`，导致每条带 `__GTMCP_S_` 的包装命令均写入 `ConsoleHost_history.txt`，且 10 行历史预测列表频繁重绘并在 `strip_ansi=False` 下干扰输出。
     - 修复：在 `PtySession.run()` 首次执行 PowerShell 命令前自动静默发送紧凑初始化语句 `if(Get-Module PSReadLine){Set-PSReadLineOption -HistorySaveStyle SaveNothing -EA 0;Set-PSReadLineOption -PredictionSource None -EA 0}`（131 字节，不触发 180 列折行，兼容 PowerShell 5.1/7.x，且延迟到首次 `session_run` 执行以免误向 SSH 密码/host key 交互提示发送命令）。
  3. **目标不可达、连接挂起与进程提前退出缺少明确信号且允许盲写**（`src/gulei_terminal_mcp/pty_session.py`、`src/gulei_terminal_mcp/server.py`）
     - 现象与根因：主机离线挂起时 `session_open` 仅返回 `alive: true, ready: false` 与空输出；遇到立即断开（如 `Connection closed`）时，旧逻辑因 `total_chars > 0` 甚至误判为 `alive: false, ready: true`；随后 `session_run` 仍盲写包装命令干等到超时。
     - 修复：PTY 收到 EOF 时短暂等待子进程回收并将 `ready` 强制置为 `False`；`SessionOpenOutput` 新增 `warning` 字段区分提前退出、无输出疑似挂起、以及 `wait_for` 未命中三类告警，`SessionSummaryOutput` 同步暴露 `ready`；`session_run` 对已结束或未就绪会话直接报错拦截，并提供 `force: bool = False` 供显式覆盖（执行成功后自动恢复就绪态）。
  4. **`file_pull` 失败丢失退出码/stderr 并残留空目录（及 MCP SDK v2 异常吞没）**（`src/gulei_terminal_mcp/transfer.py`、`src/gulei_terminal_mcp/server.py`）
     - 现象与根因：一是在 `mcp` Python SDK v2 中，工具函数抛出普通 `RuntimeError`/`ValueError` 等异常会被 `MCPServer` 当作未预期崩溃包成 `UnexpectedToolError`，强制截断为泛泛的 `Error executing tool <name>`，只有抛出 `mcp.server.mcpserver.exceptions.ToolError` 才会把真实错误消息透传给模型；二是 `src/gulei_terminal_mcp/transfer.py` 失败时丢掉了退出码且未清理本次新建的目录。
     - 修复：在 `src/gulei_terminal_mcp/transfer.py` 统一保留退出码与 `stderr`/`stdout` 详情，并通过 `_mkdir_tracking` + `_cleanup_empty_dirs` 在失败或超时时由深到浅清理本次新建的空目录（含 `scp` 中途创建的空壳子目录），绝不触碰已有目录或非空目录；在 `src/gulei_terminal_mcp/server.py` 新增 `_map_tool_errors` 上下文管理器，将全部工具的预期业务异常转为 `ToolError` 完整透传。
  5. **递归 `file_pull` / `file_push` 返回目录路径与统计信息不完整**（`src/gulei_terminal_mcp/transfer.py`、`src/gulei_terminal_mcp/server.py`）
     - 根因：未区分 `scp -r`（目标已存在目录或带尾斜杠时嵌套为 `<dst>/<remote_basename>`，目标不存在且无尾斜杠时直接保存为 `<dst>`）与 `rsync`（远端不带尾斜杠嵌套、带尾斜杠平铺）的落盘规则，且未统计目录文件数与总字节数。
     - 修复：`TransferResult` 与 `FileTransferOutput` 新增 `files_transferred` 字段，按实际传输前目标态与工具语义精确解析实际落盘 `local_path` 并递归统计文件数与总字节数（不跟随符号链接），同时在 `file_pull` 工具说明中写明 `scp`/`rsync` 目录嵌套规则。
  6. **PowerShell 会话关闭恒返 `exit_code: 255`**（`src/gulei_terminal_mcp/pty_session.py`）
     - 修复：`PtySession.close()` 对空闲且已就绪的 PowerShell 会话先发送 `exit\r` 并给予 1.0s 优雅退出宽限（POSIX 为 `Ctrl-D` + 0.4s，未就绪挂起会话直接跳过宽限强清），实测远程 Windows 11 主机稳定返回 `exit_code: 0`。
- **平台踩坑备忘**：
  - `mcp` Python SDK v2 中，业务可预期错误必须显式抛 `mcp.server.mcpserver.exceptions.ToolError`，否则客户端只能看到 `Error executing tool <name>`。
  - Windows ConPTY 在 180 列宽下对超长单行回显遵循 VT100 `xenl` 延迟自动折行语义，追踪光标行号必须同时结合列宽与 `CUP/CUD/SU` 序列，否则中屏 CUP 行差会偏大 1 行。
  - Windows `OpenSSH + ConPTY + pwsh` 执行 `exit` 的退出往返通常需 0.3~0.8s，宽限时间过短（如 0.25s）会提前触发强杀仍返 255。
- **验证结果**：`uv run pyright`（0 错误）、`uv run ruff check .`、`uv run ruff format --check .`、`uv run pytest`（41 项全通过，覆盖 ConPTY CUP/CUD/VPA/SU/自动折行、模拟 PowerShell 禁用 PSReadLine 与优雅退出、挂起/提前退出会话拦截、`file_pull` 失败清目录与嵌套统计、以及 MCP `ToolError` 端到端透传），以及远程 Windows 11 主机实机 12 项全量回归验证全部通过（`Write-Output a; ''; 'b'` 中屏与底行滚屏均精准返回 `a\n\nb`、`Get-PSDrive | ft` 与 `Format-List` 毫秒级返回 `exit_code=0`、`PredictionSource=None` / `HistorySaveStyle=SaveNothing` 生效且历史文件无新 `__GTMCP_` 污染、`session_close` 返回 `exit_code=0`、`file_pull` 失败透传 `退出码 1` 与 `stderr` 并清理空目录、递归下载准确返回落盘目录及 `2` 文件 / `45409` 字节）。

### 2026-12-03 · Linux SSH 实战体验与全量源码审计修复

- **使用场景**：在 macOS 本机通过 `gulei-terminal-mcp` 连接云端 Ubuntu 24.04 主机执行 Nginx 配置、安装 `acme.sh`、签发 Let's Encrypt IP 证书与定时任务验证，随后通读 `pty_session.py`、`server.py`、`cleaner.py`、`transfer.py` 及测试套件进行源码审计。
- **实测亮点**：
  - `session_run` 的双哨兵提取、回显与 ANSI 剥离、真实 `exit_code` 返回以及 `session_open` 的登录就绪等待整体非常稳定，明显优于裸 PTY 轮询方案。
- **澄清项（非工具缺陷）**：
  - 外层工具调用耗时有时比 `session_run` 返回的 `duration_ms` 多出数秒，经查 `src/gulei_terminal_mcp/pty_session.py` 计时覆盖完整 `run()` 生命周期，工具内部无隐藏等待，差值来自上层 MCP 客户端的确认审批等待。
- **发现并已修复的问题**：
  1. **含空格与中文文件名的远端 SHA256 校验必失败**（`src/gulei_terminal_mcp/transfer.py`）
     - 根因：`_remote_sha256` 中对 `filename_hint` 做过 `shlex.quote` 后又放进双引号 `p="$p/{name_quoted}"`，导致单引号成为字面量路径字符而报 `__MISSING__`。
     - 修复：改为 `p="$p/"{name_quoted}`，并补充真实本地 `/bin/sh` 执行含空格中文文件名的回归测试。
  2. **大输出期间的快速过滤优化在真实 PTY 下几乎失效**（`src/gulei_terminal_mcp/pty_session.py`）
     - 根因：旧条件 `token in raw and (end_prefix in raw or "\x1b" in raw or "\r" in raw)` 在收到带 `token` 的命令回显后因 PTY 换行恒含 `\r` 而恒为真，导致大输出时每个 chunk 都触发全量清洗与正则扫描（$O(N^2)$）。
     - 修复：改为仅对新增尾部重叠窗口探测 `token` 与 `end_pattern`，命中后再对完整输出执行唯一一次全量清洗。
  3. **`session_interact` 静默等待模式超时未标记 `timed_out=True`**（`src/gulei_terminal_mcp/pty_session.py`）
     - 根因：仅 `wait_for` 分支设置 `timed_out`，`settle_ms > 0` 分支干等到 `deadline` 无输出或持续刷屏未落稳时仍返回 `timed_out=False`。
     - 修复：让 `_wait_for_settle` 返回是否落稳的布尔值，两种耗尽 `deadline` 场景统一返回 `timed_out=True`。
  4. **POSIX 复杂/多行/超长命令在交互式 PTY 下的行编辑器干扰与 `MAX_CANON` 丢字节**（`src/gulei_terminal_mcp/pty_session.py`）
     - 根因一：旧实现将含 `\n` 或 `#` 的命令按明文 `{ ... }` 多行发送到 PTY，含 `\t` 缩进时可能触发交互式 Tab 补全弹窗，引号未闭合或折行输入在交互式 `zsh` `zle` 切换 PS2 时还会丢字节或卡死整条会话。
     - 根因二：macOS 内核 PTY 在 `ICANON` 模式下存在 1024 字节 `MAX_CANON` / `TTYHOG` 缓冲上限；连发两条 `session_run` 时，若第二条命令超过 1024 字节且恰好落入前一条命令收尾与 `zsh` 重新切回 `zle` raw 模式之间的瞬态 `ICANON` 窗口（或对端持续处于 `ICANON`/慢消费状态），内核会直接静默丢弃尾部字节导致超时卡死。
     - 修复：对含 `\n`、`\t`、`#`、尾 `&`、尾 `\` 或超长单行（>500 字节）的命令统一采用 Base64 + `eval`（PowerShell 走 Base64 + `ScriptBlock`）；当编码长度超过 384 字符时，自动拆分为每片 <500 字节的独立完整赋值命令并附带防回显 ACK 哨兵，通过事件驱动逐片停等握手背压传输，彻底避免触碰内核 PTY 缓冲上限且无需猜测固定 `sleep` 毫秒数。
     - 解码失败兜底：目标机缺少可用 `base64`（既无 `-d` 也无 `-D`）时，若不处理会变成 `eval ""` 并返回 `exit_code=0`（报错在开始哨兵之前被截掉），即未执行却误报成功；现由 `_posix_decode_eval_command` 仅在解码成功时追加哨兵字符 `x`，`__gtm_s` 为空则在哨兵内输出 `base64 decode failed on target` 并返回 `127`。
     - 结构化执行只保留 `_build_run_plan` 一个入口，不提供把分片拼成一次性突发写入的包装函数。
     - 平台踩坑备忘：切勿在交互式 `zsh` 的单引号 Base64 中插入 `\n` 折行（`zle` 切 PS2 会丢字节），也不要无背压连续突发写入多条 >512B 赋值行（macOS PTY `TTYHOG` 队列溢出同样会丢字节）。
  5. **`transfer.py` 的四处跨平台与转义隐患**（`src/gulei_terminal_mcp/transfer.py`）
     - macOS 自带 `openrsync`（protocol 29）不支持 `-s` / `--protect-args`，改为在 `use_rsync=True` 时通过 `_quote_rsync_remote_path` 转义远端路径并保留 `~/` 展开。
     - GNU rsync >= 3.2.4 默认自行反斜杠转义远端参数，若本机装了 Homebrew rsync 会把手动引号当成文件名字符；`_run_subprocess` 为子进程注入 `RSYNC_OLD_ARGS=1` 统一为远端 Shell 解析语义（openrsync 与旧版忽略该变量），使同一套转义在全部版本下正确。
     - `file_pull` 拉取 Windows 反斜杠路径（如 `C:\Users\...\a.log`）到本地目录时，改用 `_remote_basename` 同时兼容 `/` 与 `\`，确保正常统计大小与校验 SHA256。
     - 远端 `python3` 哈希兜底移除 Python 3.11+ 专属的 `hashlib.file_digest`，改为全版本兼容的 64KB 流式分块计算（兼容 Ubuntu 20.04 等旧机 Python 3.8）。
  6. **`session_close` 空闲 SSH 恒返 `exit_code: 255` 及多会话串行关闭**（`src/gulei_terminal_mcp/pty_session.py`）
     - 修复：空闲 POSIX 会话关闭时先发送 `Ctrl-D`（EOF）并给予 0.25s 宽限让 Shell/SSH 优雅以 `0` 退出，超时仍走关闭 PTY + 进程组 `SIGTERM` → `SIGKILL` 强清理；`close_all()` 改为 `asyncio.gather(..., return_exceptions=True)` 并发关闭，单个会话关闭异常不影响其余会话，返回实际成功关闭数。
  7. **`session_interact` 静默等待模式的超时语义**：`timeout` 内始终无任何输出也返回 `timed_out=True`，已写入 `src/gulei_terminal_mcp/server.py` 工具说明，发送无回显按键时不必当作异常。
- **验证结果**：`uv run pyright`（0 错误）、`uv run ruff check .`、`uv run ruff format --check .`、`uv run pytest`（33 项，含 `base64` 缺失返回 127、`close_all` 异常隔离、`RSYNC_OLD_ARGS` 注入等回归测试）及 20 次 `zsh` 竞态 + 10 次 `/bin/sh` 8.5KB 大脚本压测全部通过。
