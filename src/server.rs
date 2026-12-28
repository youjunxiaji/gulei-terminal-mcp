//! 基于官方 MCP Rust SDK（rmcp）的终端与文件传输服务端。

use std::collections::HashMap;
use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::pty_session::{
    ControlChar, DEFAULT_COLS, DEFAULT_MAX_CHARS, DEFAULT_ROWS, InteractOptions, InteractResult,
    OpenSessionOptions, RunOptions, RunResult, SessionInfo, SessionManager, ShellKind,
};
use crate::transfer::{
    CommandRunner, FilePullOptions, FilePushOptions, TransferDirection, TransferMethod,
    TransferResult, default_runner, file_pull_with_runner, file_push_with_runner,
};

const SERVER_NAME: &str = "gulei-terminal-mcp";
const SERVER_TITLE: &str = "Gulei Terminal MCP";
const SERVER_DESCRIPTION: &str = "轻量级事件驱动持久终端与文件传输 MCP 服务";
const SERVER_INSTRUCTIONS: &str = "轻量级事件驱动持久终端与文件传输服务。\
日常命令执行优先使用 session_run（自动剥离回显与进度条并返回 exit_code）；\
需要输入 sudo 密码、交互确认、REPL 或发送 Ctrl-C 时使用 session_interact；\
传输文件或目录统一使用 file_push / file_pull，无需通过终端拼接 Base64；\
操作完成后及时调用 session_close 关闭会话。";

const DEFAULT_OPEN_READY_TIMEOUT: f64 = 10.0;
const DEFAULT_OPEN_SETTLE_MS: i64 = 300;
const DEFAULT_RUN_TIMEOUT: f64 = 30.0;
const DEFAULT_INTERACT_TIMEOUT: f64 = 15.0;
const DEFAULT_INTERACT_SETTLE_MS: i64 = 200;
const DEFAULT_TRANSFER_TIMEOUT: f64 = 120.0;

fn default_cols() -> u16 {
    DEFAULT_COLS
}

fn default_rows() -> u16 {
    DEFAULT_ROWS
}

fn default_max_chars() -> i64 {
    i64::try_from(DEFAULT_MAX_CHARS).unwrap_or(i64::MAX)
}

fn default_open_ready_timeout() -> f64 {
    DEFAULT_OPEN_READY_TIMEOUT
}

fn default_open_settle_ms() -> i64 {
    DEFAULT_OPEN_SETTLE_MS
}

fn default_run_timeout() -> f64 {
    DEFAULT_RUN_TIMEOUT
}

fn default_interact_timeout() -> f64 {
    DEFAULT_INTERACT_TIMEOUT
}

fn default_interact_settle_ms() -> i64 {
    DEFAULT_INTERACT_SETTLE_MS
}

fn default_transfer_timeout() -> f64 {
    DEFAULT_TRANSFER_TIMEOUT
}

fn default_true() -> bool {
    true
}

/// 将允许负值的毫秒参数安全钳位为非负 `u64`（`<= 0` 视为 `0`）。
fn clamp_non_negative_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

/// 将允许负值的字符上限参数安全钳位为非负 `usize`（`<= 0` 视为 `0`，即不限制）。
fn clamp_non_negative_usize(value: i64) -> usize {
    if value <= 0 {
        0
    } else {
        usize::try_from(value).unwrap_or(usize::MAX)
    }
}

/// `session_open` 工具入参。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SessionOpenParams {
    /// 启动命令（如 `"ssh prod-server"`），留空则启动本机默认 Shell。
    #[serde(default)]
    pub command: Option<String>,
    /// 可选会话别名，便于在列表中识别。
    #[serde(default)]
    pub name: Option<String>,
    /// 目标 Shell 类型，Linux/macOS 选 `"posix"`，Windows PowerShell 选 `"powershell"`。
    #[serde(default)]
    pub shell: ShellKind,
    /// 终端列宽，默认 180 以减少长日志折行。
    #[serde(default = "default_cols")]
    pub cols: u16,
    /// 终端行数，默认 48。
    #[serde(default = "default_rows")]
    pub rows: u16,
    /// 本地子进程初始工作目录。
    #[serde(default)]
    pub cwd: Option<String>,
    /// 额外注入到子进程的环境变量。
    #[serde(default)]
    pub env: Option<HashMap<String, String>>,
    /// 可选正则模式；提供时等待输出匹配提示符再返回。
    #[serde(default)]
    pub wait_for: Option<String>,
    /// 等待就绪的最大秒数，默认 10 秒。
    #[serde(default = "default_open_ready_timeout")]
    pub ready_timeout: f64,
    /// 输出静默判定毫秒数，默认 300 毫秒；设为 0 或负值则跳过启动等待。
    #[serde(default = "default_open_settle_ms")]
    pub settle_ms: i64,
}

/// `session_run` 工具入参。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SessionRunParams {
    /// 目标会话 ID。
    pub session_id: String,
    /// 待执行的单行或多行命令。
    pub command: String,
    /// 最大等待秒数，默认 30 秒。
    #[serde(default = "default_run_timeout")]
    pub timeout: f64,
    /// 是否剥离 ANSI 转义序列并折叠同行进度条，默认 true。
    #[serde(default = "default_true")]
    pub strip_ansi: bool,
    /// 返回输出的最大字符数，超出时保留首尾并省略中间，默认 32000；设为 0 或负值表示不限制。
    #[serde(default = "default_max_chars")]
    pub max_chars: i64,
    /// 可选覆盖本次执行的 Shell 类型，留空则沿用会话创建时的类型。
    #[serde(default)]
    pub shell: Option<ShellKind>,
    /// 设为 true 时允许对 `ready=false` 的未就绪会话强制执行命令，默认 false。
    #[serde(default)]
    pub force: bool,
}

/// `session_interact` 工具入参。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SessionInteractParams {
    /// 目标会话 ID。
    pub session_id: String,
    /// 待发送的原始文本（如密码、`"y"`）；留空表示仅读取新输出。
    #[serde(default)]
    pub input_text: String,
    /// 可选控制字符名称（`"c"` 发送 Ctrl-C、`"d"` 发送 EOF、`"z"` 发送 Ctrl-Z、`"l"` 清屏），与 `input_text` 互斥。
    #[serde(default)]
    pub control_char: Option<ControlChar>,
    /// 是否在 `input_text` 末尾自动追加回车提交符 `\r`，默认 false。
    #[serde(default)]
    pub append_newline: bool,
    /// 可选正则模式；提供时等待输出匹配该正则后立即返回。
    #[serde(default)]
    pub wait_for: Option<String>,
    /// 最大等待秒数，默认 15 秒。
    #[serde(default = "default_interact_timeout")]
    pub timeout: f64,
    /// 未提供 `wait_for` 时的输出静默窗口毫秒数，默认 200；设为 0 或负值表示不等待静默。
    #[serde(default = "default_interact_settle_ms")]
    pub settle_ms: i64,
    /// 是否剥离 ANSI 并折叠同行进度条，默认 true。
    #[serde(default = "default_true")]
    pub strip_ansi: bool,
    /// 返回输出的最大字符数，默认 32000；设为 0 或负值表示不限制。
    #[serde(default = "default_max_chars")]
    pub max_chars: i64,
}

/// `session_close` 工具入参。
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct SessionCloseParams {
    /// 待关闭的会话 ID；当 `close_all=false` 时必填。
    #[serde(default)]
    pub session_id: Option<String>,
    /// 设为 true 时关闭全部活跃会话。
    #[serde(default)]
    pub close_all: bool,
}

/// `file_push` 工具入参。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FilePushParams {
    /// `~/.ssh/config` 主机别名或 `user@host`。
    pub host: String,
    /// 本地文件或目录路径。
    pub local_path: String,
    /// 远端目标路径。
    pub remote_path: String,
    /// 上传目录时设为 true。
    #[serde(default)]
    pub recursive: bool,
    /// 设为 true 时使用 `rsync` 增量同步，默认使用 `scp`。
    #[serde(default)]
    pub use_rsync: bool,
    /// 单文件上传后是否校验两端 SHA256，默认 true。
    #[serde(default = "default_true")]
    pub verify_checksum: bool,
    /// 传输超时秒数，默认 120 秒。
    #[serde(default = "default_transfer_timeout")]
    pub timeout: f64,
}

/// `file_pull` 工具入参。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FilePullParams {
    /// `~/.ssh/config` 主机别名或 `user@host`。
    pub host: String,
    /// 远端文件或目录路径。
    pub remote_path: String,
    /// 本地目标路径（自动创建不存在的父目录，失败时自动清理本次新建的空目录）。
    pub local_path: String,
    /// 下载目录时设为 true。
    #[serde(default)]
    pub recursive: bool,
    /// 设为 true 时使用 `rsync` 增量同步，默认使用 `scp`。
    #[serde(default)]
    pub use_rsync: bool,
    /// 单文件下载后是否校验两端 SHA256，默认 true。
    #[serde(default = "default_true")]
    pub verify_checksum: bool,
    /// 传输超时秒数，默认 120 秒。
    #[serde(default = "default_transfer_timeout")]
    pub timeout: f64,
}

/// `session_open` 返回结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionOpenOutput {
    /// 会话唯一 ID。
    pub session_id: String,
    /// 可选会话别名。
    pub name: Option<String>,
    /// 启动命令。
    pub command: String,
    /// 目标 Shell 类型。
    pub shell: ShellKind,
    /// 子进程 PID。
    pub pid: i64,
    /// 子进程是否仍在运行。
    pub alive: bool,
    /// 会话是否已就绪。
    pub ready: bool,
    /// 启动期间采集的初始输出。
    pub initial_output: String,
    /// 未就绪或提前退出时的明确告警文案。
    pub warning: Option<String>,
}

/// `session_run` 返回结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionRunOutput {
    /// 目标会话 ID。
    pub session_id: String,
    /// 清洗后的命令输出正文。
    pub output: String,
    /// 命令真实退出码，超时或未捕获时为 null。
    pub exit_code: Option<i64>,
    /// 是否超时。
    pub timed_out: bool,
    /// 输出是否因超过 `max_chars` 被截断。
    pub truncated: bool,
    /// 执行耗时（毫秒）。
    pub duration_ms: u64,
}

impl From<RunResult> for SessionRunOutput {
    fn from(result: RunResult) -> Self {
        Self {
            session_id: result.session_id,
            output: result.output,
            exit_code: result.exit_code,
            timed_out: result.timed_out,
            truncated: result.truncated,
            duration_ms: result.duration_ms,
        }
    }
}

/// `session_interact` 返回结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionInteractOutput {
    /// 目标会话 ID。
    pub session_id: String,
    /// 增量读取到的输出文本。
    pub output: String,
    /// 是否命中 `wait_for` 正则。
    pub matched: bool,
    /// 命中的正则匹配片段。
    pub match_text: Option<String>,
    /// 是否超时（含静默等待模式下无输出或持续刷新未落稳）。
    pub timed_out: bool,
    /// 会话流是否已到达 EOF。
    pub eof: bool,
    /// 输出是否因超过 `max_chars` 被截断。
    pub truncated: bool,
    /// 交互耗时（毫秒）。
    pub duration_ms: u64,
}

impl From<InteractResult> for SessionInteractOutput {
    fn from(result: InteractResult) -> Self {
        Self {
            session_id: result.session_id,
            output: result.output,
            matched: result.matched,
            match_text: result.match_text,
            timed_out: result.timed_out,
            eof: result.eof,
            truncated: result.truncated,
            duration_ms: result.duration_ms,
        }
    }
}

/// 单个会话摘要结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionSummaryOutput {
    /// 会话唯一 ID。
    pub session_id: String,
    /// 可选会话别名。
    pub name: Option<String>,
    /// 启动命令。
    pub command: String,
    /// 目标 Shell 类型。
    pub shell: ShellKind,
    /// 子进程是否仍在运行。
    pub alive: bool,
    /// 会话是否已就绪。
    pub ready: bool,
    /// 子进程退出码，未退出时为 null。
    pub exit_code: Option<i64>,
    /// 子进程 PID。
    pub pid: i64,
    /// 终端列宽。
    pub cols: u16,
    /// 终端行数。
    pub rows: u16,
    /// 会话创建 UTC 时间戳。
    pub created_at: String,
    /// 会话最近活跃 UTC 时间戳。
    pub last_active_at: String,
    /// 缓冲区累计字符数。
    pub buffer_chars: usize,
}

impl From<SessionInfo> for SessionSummaryOutput {
    fn from(info: SessionInfo) -> Self {
        Self {
            session_id: info.session_id,
            name: info.name,
            command: info.command,
            shell: info.shell,
            alive: info.alive,
            ready: info.ready,
            exit_code: info.exit_code,
            pid: info.pid,
            cols: info.cols,
            rows: info.rows,
            created_at: info.created_at,
            last_active_at: info.last_active_at,
            buffer_chars: info.buffer_chars,
        }
    }
}

/// `session_list` 返回结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionListOutput {
    /// 当前维护的会话总数。
    pub count: usize,
    /// 按创建顺序排列的会话详情列表。
    pub sessions: Vec<SessionSummaryOutput>,
}

/// `session_close` 返回结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionCloseOutput {
    /// 本次关闭的会话数量。
    pub closed_count: usize,
    /// 关闭单个会话时返回对应会话 ID，批量关闭时为 null。
    pub session_id: Option<String>,
    /// 关闭单个会话时的子进程退出码，批量关闭或未知时为 null。
    pub exit_code: Option<i64>,
}

/// `file_push` / `file_pull` 返回结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileTransferOutput {
    /// 文件传输方向（`"push"` 或 `"pull"`）。
    pub direction: TransferDirection,
    /// 远端主机别名或 `user@host`。
    pub host: String,
    /// 本地文件或实际落盘目录路径。
    pub local_path: String,
    /// 远端文件或目录路径。
    pub remote_path: String,
    /// 实际使用的传输工具（`"scp"` 或 `"rsync"`）。
    pub method: TransferMethod,
    /// 传输的文件数量。
    pub files_transferred: Option<u64>,
    /// 传输的总字节数。
    pub bytes_transferred: Option<u64>,
    /// 单文件 SHA256 摘要。
    pub sha256: Option<String>,
    /// 校验是否通过，跳过或无法校验时为 null。
    pub verified: Option<bool>,
    /// 校验说明或跳过原因。
    pub verify_note: Option<String>,
    /// 传输总耗时（毫秒）。
    pub duration_ms: u64,
    /// 传输细节与工具输出摘要。
    pub detail: String,
}

impl From<TransferResult> for FileTransferOutput {
    fn from(result: TransferResult) -> Self {
        Self {
            direction: result.direction,
            host: result.host,
            local_path: result.local_path,
            remote_path: result.remote_path,
            method: result.method,
            files_transferred: result.files_transferred,
            bytes_transferred: result.bytes_transferred,
            sha256: result.sha256,
            verified: result.verified,
            verify_note: result.verify_note,
            duration_ms: result.duration_ms,
            detail: result.detail,
        }
    }
}

/// Gulei Terminal MCP 服务端。
#[derive(Clone)]
pub struct TerminalServer {
    manager: SessionManager,
    runner: Arc<dyn CommandRunner>,
    tool_router: ToolRouter<Self>,
}

impl Default for TerminalServer {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalServer {
    /// 创建默认配置的服务端实例。
    pub fn new() -> Self {
        Self::with_components(SessionManager::new(), default_runner())
    }

    /// 使用指定会话管理器与子进程执行器创建服务端实例（便于测试注入）。
    pub fn with_components(manager: SessionManager, runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            manager,
            runner,
            tool_router: Self::tool_router(),
        }
    }

    /// 访问底层会话管理器。
    pub fn manager(&self) -> &SessionManager {
        &self.manager
    }

    /// 访问底层传输子进程执行器。
    pub fn runner(&self) -> &Arc<dyn CommandRunner> {
        &self.runner
    }

    /// 并发关闭全部活跃终端会话。
    pub async fn close_all(&self) -> usize {
        self.manager.close_all().await
    }
}

#[tool_router]
impl TerminalServer {
    /// 创建并等待一个持久 PTY 会话就绪（支持 SSH、本地 Shell、容器终端等）。
    /// 返回包含 `session_id`、进程状态、是否就绪、启动输出与未就绪警告（如有）的结构化结果。
    #[tool(
        name = "session_open",
        annotations(
            title = "打开持久终端会话",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true,
        )
    )]
    async fn session_open(
        &self,
        Parameters(params): Parameters<SessionOpenParams>,
    ) -> Result<Json<SessionOpenOutput>, String> {
        let options = OpenSessionOptions {
            command: params.command,
            name: params.name,
            shell: params.shell,
            cols: params.cols,
            rows: params.rows,
            cwd: params.cwd,
            env: params.env,
            wait_for: params.wait_for,
            ready_timeout: params.ready_timeout,
            settle_ms: clamp_non_negative_u64(params.settle_ms),
        };
        let (info, initial_output, ready) = self
            .manager
            .open_session(options)
            .await
            .map_err(|err| err.to_string())?;
        Ok(Json(SessionOpenOutput {
            session_id: info.session_id,
            name: info.name,
            command: info.command,
            shell: info.shell,
            pid: info.pid,
            alive: info.alive,
            ready,
            initial_output,
            warning: info.startup_warning,
        }))
    }

    /// 在指定持久会话中执行命令，自动剥离回显、折叠进度条并提取真实退出码。
    /// 返回包含清洗后 `output`、`exit_code`、`timed_out`、`truncated` 与耗时的结构化结果。
    #[tool(
        name = "session_run",
        annotations(
            title = "在会话中结构化执行命令",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true,
        )
    )]
    async fn session_run(
        &self,
        Parameters(params): Parameters<SessionRunParams>,
    ) -> Result<Json<SessionRunOutput>, String> {
        let session = self
            .manager
            .get(&params.session_id)
            .await
            .map_err(|err| err.to_string())?;
        let options = RunOptions {
            timeout: params.timeout,
            strip_ansi: params.strip_ansi,
            max_chars: clamp_non_negative_usize(params.max_chars),
            shell: params.shell,
            force: params.force,
        };
        let result = session
            .run(&params.command, options)
            .await
            .map_err(|err| err.to_string())?;
        Ok(Json(SessionRunOutput::from(result)))
    }

    /// 向会话写入交互输入并读取/等待输出，适用于密码提示、确认、Ctrl-C 或续读长输出。
    /// 静默等待模式下，`timeout` 内始终无任何输出或输出持续刷新未能落稳，均返回 `timed_out=true`。
    #[tool(
        name = "session_interact",
        annotations(
            title = "与会话进行交互式读写",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true,
        )
    )]
    async fn session_interact(
        &self,
        Parameters(params): Parameters<SessionInteractParams>,
    ) -> Result<Json<SessionInteractOutput>, String> {
        let session = self
            .manager
            .get(&params.session_id)
            .await
            .map_err(|err| err.to_string())?;
        let options = InteractOptions {
            input_text: params.input_text,
            control_char: params.control_char,
            append_newline: params.append_newline,
            wait_for: params.wait_for,
            timeout: params.timeout,
            settle_ms: clamp_non_negative_u64(params.settle_ms),
            strip_ansi: params.strip_ansi,
            max_chars: clamp_non_negative_usize(params.max_chars),
        };
        let result = session
            .interact(options)
            .await
            .map_err(|err| err.to_string())?;
        Ok(Json(SessionInteractOutput::from(result)))
    }

    /// 查看当前维护的全部持久终端会话状态。
    /// 返回包含会话总数与各会话详情列表的结构化结果。
    #[tool(
        name = "session_list",
        annotations(
            title = "列出全部终端会话",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false,
        )
    )]
    async fn session_list(&self) -> Result<Json<SessionListOutput>, String> {
        let infos = self.manager.list_sessions().await;
        let sessions: Vec<SessionSummaryOutput> =
            infos.into_iter().map(SessionSummaryOutput::from).collect();
        Ok(Json(SessionListOutput {
            count: sessions.len(),
            sessions,
        }))
    }

    /// 关闭指定会话或一次性关闭全部会话并清理进程组。
    /// 返回包含已关闭数量与退出码的结构化结果。
    #[tool(
        name = "session_close",
        annotations(
            title = "关闭终端会话",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false,
        )
    )]
    async fn session_close(
        &self,
        Parameters(params): Parameters<SessionCloseParams>,
    ) -> Result<Json<SessionCloseOutput>, String> {
        if params.close_all {
            let closed_count = self.manager.close_all().await;
            return Ok(Json(SessionCloseOutput {
                closed_count,
                session_id: None,
                exit_code: None,
            }));
        }

        let Some(session_id) = params.session_id.filter(|id| !id.is_empty()) else {
            return Err("请提供 session_id，或将 close_all 设为 True".to_owned());
        };

        let exit_code = self
            .manager
            .close_session(&session_id)
            .await
            .map_err(|err| err.to_string())?;
        Ok(Json(SessionCloseOutput {
            closed_count: 1,
            session_id: Some(session_id),
            exit_code,
        }))
    }

    /// 复用本机 `~/.ssh/config` 上传本地文件或目录到远程主机。
    /// 返回包含传输方式、文件数、字节数、SHA256 与校验状态的结构化结果。
    #[tool(
        name = "file_push",
        annotations(
            title = "上传文件或目录到远程主机",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true,
        )
    )]
    async fn file_push(
        &self,
        Parameters(params): Parameters<FilePushParams>,
    ) -> Result<Json<FileTransferOutput>, String> {
        let options = FilePushOptions {
            host: params.host,
            local_path: params.local_path,
            remote_path: params.remote_path,
            recursive: params.recursive,
            use_rsync: params.use_rsync,
            verify_checksum: params.verify_checksum,
            timeout: params.timeout,
        };
        let result = file_push_with_runner(options, self.runner.as_ref())
            .await
            .map_err(|err| err.to_string())?;
        Ok(Json(FileTransferOutput::from(result)))
    }

    /// 复用本机 `~/.ssh/config` 从远程主机下载文件或目录到本地。
    /// 递归下载目录嵌套规则：
    /// - 使用 `scp`（默认）时：若 `local_path` 为已存在目录或以 `/` 结尾，远端目录会嵌套落盘至 `<local_path>/<远端目录名>`；若 `local_path` 尚不存在且不带尾斜杠，则直接落盘为 `<local_path>`。
    /// - 使用 `rsync` 时：`remote_path` 不带尾斜杠会嵌套为 `<local_path>/<远端目录名>`，带尾斜杠 `/` 则将目录内容平铺至 `<local_path>`。
    /// 返回包含实际落盘路径 `local_path`、传输方式、`files_transferred`、`bytes_transferred`、SHA256 与校验状态的结构化结果。
    #[tool(
        name = "file_pull",
        annotations(
            title = "从远程主机下载文件或目录",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true,
        )
    )]
    async fn file_pull(
        &self,
        Parameters(params): Parameters<FilePullParams>,
    ) -> Result<Json<FileTransferOutput>, String> {
        let options = FilePullOptions {
            host: params.host,
            remote_path: params.remote_path,
            local_path: params.local_path,
            recursive: params.recursive,
            use_rsync: params.use_rsync,
            verify_checksum: params.verify_checksum,
            timeout: params.timeout,
        };
        let result = file_pull_with_runner(options, self.runner.as_ref())
            .await
            .map_err(|err| err.to_string())?;
        Ok(Json(FileTransferOutput::from(result)))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for TerminalServer {
    fn get_info(&self) -> ServerConfig {
        let server_info = Implementation::new(SERVER_NAME, env!("CARGO_PKG_VERSION"))
            .with_title(SERVER_TITLE)
            .with_description(SERVER_DESCRIPTION);
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(server_info)
            .with_instructions(SERVER_INSTRUCTIONS)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn test_clamp_non_negative_helpers_handle_negative_and_boundary_values() {
        assert_eq!(clamp_non_negative_u64(i64::MIN), 0);
        assert_eq!(clamp_non_negative_u64(-1), 0);
        assert_eq!(clamp_non_negative_u64(0), 0);
        assert_eq!(clamp_non_negative_u64(300), 300);

        assert_eq!(clamp_non_negative_usize(i64::MIN), 0);
        assert_eq!(clamp_non_negative_usize(-1), 0);
        assert_eq!(clamp_non_negative_usize(0), 0);
        assert_eq!(clamp_non_negative_usize(32_000), 32_000);
    }

    #[test]
    fn test_params_deserialize_explicit_nulls_and_negative_clamped_fields() {
        let open: SessionOpenParams = serde_json::from_value(json!({
            "command": null,
            "name": null,
            "cwd": null,
            "env": null,
            "wait_for": null,
            "settle_ms": -1
        }))
        .expect("SessionOpenParams 应接受显式 null 与负值 settle_ms");
        assert!(open.command.is_none());
        assert!(open.name.is_none());
        assert!(open.cwd.is_none());
        assert!(open.env.is_none());
        assert!(open.wait_for.is_none());
        assert_eq!(open.shell, ShellKind::platform_default());
        assert_eq!(clamp_non_negative_u64(open.settle_ms), 0);

        let run: SessionRunParams = serde_json::from_value(json!({
            "session_id": "s-1",
            "command": "echo hi",
            "shell": null,
            "max_chars": -1
        }))
        .expect("SessionRunParams 应接受显式 null shell 与负值 max_chars");
        assert!(run.shell.is_none());
        assert_eq!(clamp_non_negative_usize(run.max_chars), 0);

        let interact: SessionInteractParams = serde_json::from_value(json!({
            "session_id": "s-1",
            "control_char": null,
            "wait_for": null,
            "settle_ms": -5,
            "max_chars": -10
        }))
        .expect("SessionInteractParams 应接受显式 null 与负值参数");
        assert!(interact.control_char.is_none());
        assert!(interact.wait_for.is_none());
        assert_eq!(clamp_non_negative_u64(interact.settle_ms), 0);
        assert_eq!(clamp_non_negative_usize(interact.max_chars), 0);

        let close: SessionCloseParams = serde_json::from_value(json!({
            "session_id": null,
            "close_all": false
        }))
        .expect("SessionCloseParams 应接受显式 null session_id");
        assert!(close.session_id.is_none());
        assert!(!close.close_all);
    }

    #[test]
    fn test_output_structs_preserve_windows_u32_exit_codes() {
        let windows_ntstatus: i64 = 3_221_225_786;
        let output = SessionRunOutput {
            session_id: "s-win".to_owned(),
            output: String::new(),
            exit_code: Some(windows_ntstatus),
            timed_out: false,
            truncated: false,
            duration_ms: 12,
        };
        let encoded = serde_json::to_value(&output).expect("序列化大退出码失败");
        assert_eq!(encoded["exit_code"], json!(3_221_225_786_i64));
    }
}
