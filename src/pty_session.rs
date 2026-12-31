//! 基于 portable-pty 与 tokio 的跨平台事件驱动持久终端会话引擎。

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::LazyLock;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use jiff::Timestamp;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use rand::Rng as _;
use regex::{Regex, RegexBuilder};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinSet;

use crate::cleaner::{advance_cursor_row, clean_terminal_output, truncate_output};

pub const DEFAULT_COLS: u16 = 180;
pub const DEFAULT_ROWS: u16 = 48;
pub const DEFAULT_MAX_CHARS: usize = 32_000;
pub const MAX_BUFFER_CHARS: usize = 2_000_000;
pub const WRITE_CHUNK_BYTES: usize = 512;
pub const MAX_SINGLE_LINE_BYTES: usize = 500;
pub const BASE64_CHUNK_CHARS: usize = 384;
pub const DECODE_FAILED_EXIT_CODE: i32 = 127;

const READ_CHUNK_BYTES: usize = 16_384;
const POSIX_CLOSE_GRACE_SECONDS: f64 = 0.4;
const POWERSHELL_CLOSE_GRACE_SECONDS: f64 = 1.0;
const POWERSHELL_INIT_COMMAND: &str = "if(Get-Module PSReadLine){\
Set-PSReadLineOption -HistorySaveStyle SaveNothing -EA 0;\
Set-PSReadLineOption -PredictionSource None -EA 0}";

/// 持久会话目标 Shell 类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ShellKind {
    Posix,
    Powershell,
}

impl Default for ShellKind {
    fn default() -> Self {
        Self::platform_default()
    }
}

impl ShellKind {
    /// 返回与当前运行平台默认 Shell 匹配的目标类型（Unix 为 `posix`，Windows 为 `powershell`）。
    pub fn platform_default() -> Self {
        #[cfg(windows)]
        {
            Self::Powershell
        }
        #[cfg(not(windows))]
        {
            Self::Posix
        }
    }

    /// 返回与 MCP 协议一致的小写字符串表示。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Posix => "posix",
            Self::Powershell => "powershell",
        }
    }
}

/// 支持通过名称直接发送的常用终端控制字符。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ControlChar {
    C,
    D,
    Z,
    L,
}

impl ControlChar {
    /// 返回控制字符对应的原始控制字节。
    pub fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::C => b"\x03",
            Self::D => b"\x04",
            Self::Z => b"\x1a",
            Self::L => b"\x0c",
        }
    }
}

/// 持久会话引擎可预期业务错误。
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("{0}")]
    InvalidInput(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Runtime(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

/// 打开新会话的参数集合。
#[derive(Debug, Clone)]
pub struct OpenSessionOptions {
    pub command: Option<String>,
    pub name: Option<String>,
    pub shell: ShellKind,
    pub cols: u16,
    pub rows: u16,
    pub cwd: Option<String>,
    pub env: Option<HashMap<String, String>>,
    pub wait_for: Option<String>,
    pub ready_timeout: f64,
    pub settle_ms: u64,
}

impl Default for OpenSessionOptions {
    fn default() -> Self {
        Self {
            command: None,
            name: None,
            shell: ShellKind::default(),
            cols: DEFAULT_COLS,
            rows: DEFAULT_ROWS,
            cwd: None,
            env: None,
            wait_for: None,
            ready_timeout: 10.0,
            settle_ms: 300,
        }
    }
}

/// 结构化执行命令的参数集合。
#[derive(Debug, Clone)]
pub struct RunOptions {
    pub timeout: f64,
    pub strip_ansi: bool,
    pub max_chars: usize,
    pub shell: Option<ShellKind>,
    pub force: bool,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            timeout: 30.0,
            strip_ansi: true,
            max_chars: DEFAULT_MAX_CHARS,
            shell: None,
            force: false,
        }
    }
}

/// 交互式读写的参数集合。
#[derive(Debug, Clone)]
pub struct InteractOptions {
    pub input_text: String,
    pub control_char: Option<ControlChar>,
    pub append_newline: bool,
    pub wait_for: Option<String>,
    pub timeout: f64,
    pub settle_ms: u64,
    pub strip_ansi: bool,
    pub max_chars: usize,
}

impl Default for InteractOptions {
    fn default() -> Self {
        Self {
            input_text: String::new(),
            control_char: None,
            append_newline: false,
            wait_for: None,
            timeout: 15.0,
            settle_ms: 200,
            strip_ansi: true,
            max_chars: DEFAULT_MAX_CHARS,
        }
    }
}

/// 结构化命令执行结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunResult {
    pub session_id: String,
    pub output: String,
    pub exit_code: Option<i64>,
    pub timed_out: bool,
    pub truncated: bool,
    pub duration_ms: u64,
}

/// 交互式读写结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InteractResult {
    pub session_id: String,
    pub output: String,
    pub matched: bool,
    pub match_text: Option<String>,
    pub timed_out: bool,
    pub eof: bool,
    pub truncated: bool,
    pub duration_ms: u64,
}

/// 会话状态摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub session_id: String,
    pub name: Option<String>,
    pub command: String,
    pub shell: ShellKind,
    pub alive: bool,
    pub ready: bool,
    pub exit_code: Option<i64>,
    pub pid: i64,
    pub cols: u16,
    pub rows: u16,
    pub created_at: String,
    pub last_active_at: String,
    pub buffer_chars: usize,
    pub startup_warning: Option<String>,
}

/// 结构化命令执行计划（前置 ACK 分片、最终执行命令与双哨兵标记）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunPlan {
    pub preamble: Vec<(String, String)>,
    pub final_cmd: String,
    pub start_marker: String,
    pub end_prefix: String,
}

/// 跨缓冲区边界的增量 UTF-8 解码器。
///
/// 保留跨块截断的 1~3 字节不完整 UTF-8 前缀至下一块，遇确定的非法字节序列时输出 `\u{fffd}`，并在 EOF 时冲刷残留字节。
struct IncrementalUtf8Decoder {
    pending: Vec<u8>,
}

impl IncrementalUtf8Decoder {
    /// 创建空增量 UTF-8 解码器。
    fn new() -> Self {
        Self {
            pending: Vec::with_capacity(4),
        }
    }

    /// 增量解码一段原始字节流，保留尾部可能不完整的 UTF-8 序列供下一块续解。
    fn decode(&mut self, chunk: &[u8]) -> String {
        if chunk.is_empty() {
            return String::new();
        }
        let combined;
        let mut input: &[u8] = if self.pending.is_empty() {
            chunk
        } else {
            let mut buf = Vec::with_capacity(self.pending.len() + chunk.len());
            buf.extend_from_slice(&self.pending);
            buf.extend_from_slice(chunk);
            self.pending.clear();
            combined = buf;
            &combined
        };

        let mut out = String::new();
        loop {
            match std::str::from_utf8(input) {
                Ok(valid) => {
                    out.push_str(valid);
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0
                        && let Ok(valid) = std::str::from_utf8(&input[..valid_up_to])
                    {
                        out.push_str(valid);
                    }
                    let rest = &input[valid_up_to..];
                    match err.error_len() {
                        Some(invalid_len) => {
                            out.push('\u{fffd}');
                            input = &rest[invalid_len..];
                            if input.is_empty() {
                                break;
                            }
                        }
                        None => {
                            self.pending.extend_from_slice(rest);
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    /// EOF 时冲刷残留的不完整字节序列。
    fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let leftover = std::mem::take(&mut self.pending);
        let mut input = leftover.as_slice();
        let mut out = String::new();
        while !input.is_empty() {
            match std::str::from_utf8(input) {
                Ok(valid) => {
                    out.push_str(valid);
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0
                        && let Ok(valid) = std::str::from_utf8(&input[..valid_up_to])
                    {
                        out.push_str(valid);
                    }
                    let rest = &input[valid_up_to..];
                    match err.error_len() {
                        Some(invalid_len) => {
                            out.push('\u{fffd}');
                            input = &rest[invalid_len..];
                        }
                        None => {
                            out.push('\u{fffd}');
                            break;
                        }
                    }
                }
            }
        }
        out
    }
}

/// 返回当前 UTC 时间的秒级 ISO-8601 字符串。
fn utc_now_iso() -> String {
    Timestamp::now()
        .strftime("%Y-%m-%dT%H:%M:%S+00:00")
        .to_string()
}

/// 生成指定字节长度的小写十六进制随机字符串。
fn random_hex(num_bytes: usize) -> String {
    let mut bytes = vec![0u8; num_bytes];
    rand::rng().fill_bytes(&mut bytes);
    let mut hex = String::with_capacity(num_bytes * 2);
    for byte in bytes {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// 返回当前平台空命令时的默认回退 Shell 命令。
fn default_shell_command() -> String {
    #[cfg(windows)]
    {
        "powershell.exe".to_owned()
    }
    #[cfg(not(windows))]
    {
        std::env::var("SHELL")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "/bin/sh".to_owned())
    }
}

/// 将浮点秒数安全钳位并转换为 `Duration`，避免 `NaN`、负数或无穷大触发 panic。
fn duration_from_secs_clamped(secs: f64, min_secs: f64) -> Duration {
    const MAX_SECS: f64 = 86_400.0 * 365.0;
    let clamped = if secs.is_finite() {
        secs.clamp(min_secs, MAX_SECS)
    } else {
        min_secs
    };
    Duration::from_secs_f64(clamped)
}

/// 获取同步互斥锁并在中毒时恢复内部守卫，确保单次异常不级联拖垮会话状态读取。
fn lock_unpoison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 串行化 PTY 分配与子进程拉起，规避 macOS `openpty` 内部非线程安全竞态及 `FD_CLOEXEC` 窗口期描述符泄漏。
static PTY_SPAWN_LOCK: Mutex<()> = Mutex::new(());

/// 按 Windows 命令行参数规则（CommandLineToArgvW / CRT）拆分参数列表，保留路径反斜杠并支持双引号转义。
#[cfg(any(windows, test))]
fn split_windows_command_line(input: &str) -> Result<Vec<String>, SessionError> {
    let mut args = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let len = chars.len();
    let mut i = 0usize;

    while i < len {
        while i < len && matches!(chars[i], ' ' | '\t') {
            i += 1;
        }
        if i >= len {
            break;
        }

        let mut arg = String::new();
        let mut in_quotes = false;

        while i < len {
            let ch = chars[i];
            if ch == '\\' {
                let mut slash_count = 0usize;
                while i < len && chars[i] == '\\' {
                    slash_count += 1;
                    i += 1;
                }
                if i < len && chars[i] == '"' {
                    for _ in 0..(slash_count / 2) {
                        arg.push('\\');
                    }
                    if slash_count % 2 == 1 {
                        // 奇数个反斜杠紧跟双引号表示字面量双引号。
                        arg.push('"');
                        i += 1;
                    }
                } else {
                    for _ in 0..slash_count {
                        arg.push('\\');
                    }
                }
            } else if ch == '"' {
                if in_quotes && i + 1 < len && chars[i + 1] == '"' {
                    arg.push('"');
                    i += 2;
                } else {
                    in_quotes = !in_quotes;
                    i += 1;
                }
            } else if !in_quotes && matches!(ch, ' ' | '\t') {
                break;
            } else {
                arg.push(ch);
                i += 1;
            }
        }

        if in_quotes {
            return Err(SessionError::InvalidInput(
                "启动命令解析失败：存在未闭合的双引号".to_owned(),
            ));
        }
        args.push(arg);
    }

    Ok(args)
}

/// 按当前平台规则将命令行字符串拆分为参数列表。
fn split_command_args(command: &str) -> Result<Vec<String>, SessionError> {
    #[cfg(windows)]
    {
        split_windows_command_line(command)
    }
    #[cfg(not(windows))]
    {
        shell_words::split(command)
            .map_err(|err| SessionError::InvalidInput(format!("启动命令解析失败：{err}")))
    }
}

/// 终止并回收启动中断时残留的孤儿子进程。
fn cleanup_spawned_child(mut child: Box<dyn Child + Send + Sync>) {
    #[cfg(unix)]
    if let Some(pid) = child.process_id() {
        let _ = send_signal_to_process_group(i64::from(pid), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// 判断底层 IO 错误是否属于 PTY 对端关闭导致的断开错误。
fn is_pty_eof_error(err: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        matches!(
            err.raw_os_error(),
            Some(libc::EIO | libc::EBADF | libc::EPIPE)
        )
    }
    #[cfg(not(unix))]
    {
        let _ = err;
        false
    }
}

/// 使用闭合双哨兵包装单行 PowerShell 执行体并提取退出码。
fn wrap_powershell_command(body: &str, token: &str) -> String {
    format!(
        "$global:LASTEXITCODE=$null; '__GTMCP_S_'+'{token}'+'__'; {body}\
         $__ec=if($null -ne $global:LASTEXITCODE){{$global:LASTEXITCODE}}\
         elseif($?){{0}}else{{1}}; '__GTMCP_E_'+'{token}'+'__:'+$__ec+'__'\r"
    )
}

/// 使用闭合双哨兵包装单行 POSIX 执行体并提取退出码。
fn wrap_posix_command(body: &str, token: &str) -> String {
    let exec_part = if body.is_empty() {
        "__ec=0; ".to_owned()
    } else {
        format!("{body}; __ec=$?; ")
    };
    format!(
        "printf '\\n%s%s%s\\n' '__GTMCP_S_' '{token}' '__'; \
         {exec_part}\
         printf '\\n%s%s%s:%d__\\n' '__GTMCP_E_' '{token}' '__' \"$__ec\"\r"
    )
}

/// 生成 POSIX 下解码 Base64 脚本并在当前 Shell 作用域 `eval` 执行的双哨兵命令。
///
/// 解码成功时 `__gtm_s` 为脚本正文加哨兵字符 `x`（防止命令替换吞掉结尾换行）；
/// 目标机缺少可用 `base64` 时 `__gtm_s` 为空，此时在哨兵内输出错误并以 127 退出，不会误报成功。
fn posix_decode_eval_command(source_expr: &str, token: &str, cleanup: &str) -> String {
    format!(
        "__gtm_s=$(printf '%s' {source_expr} | (base64 -d 2>/dev/null || base64 -D 2>/dev/null) \
         && printf x); \
         {cleanup}\
         printf '\\n%s%s%s\\n' '__GTMCP_S_' '{token}' '__'; \
         if [ -n \"$__gtm_s\" ]; then eval \"${{__gtm_s%x}}\"; __ec=$?; \
         else echo 'gulei-terminal-mcp: base64 decode failed on target' >&2; \
         __ec={DECODE_FAILED_EXIT_CODE}; fi; unset __gtm_s; \
         printf '\\n%s%s%s:%d__\\n' '__GTMCP_E_' '{token}' '__' \"$__ec\"\r"
    )
}

/// 为结构化执行生成唯一执行计划，超长脚本自动拆分为带逐片 ACK 握手的定长安全分片。
pub(crate) fn build_run_plan(command: &str, token: &str, shell: ShellKind) -> RunPlan {
    let start_marker = format!("__GTMCP_S_{token}__");
    let end_prefix = format!("__GTMCP_E_{token}__");

    if shell == ShellKind::Powershell {
        let stripped = command.trim();
        if !stripped.contains('\n')
            && !stripped.contains('#')
            && stripped.len() <= MAX_SINGLE_LINE_BYTES
        {
            let body = if stripped.is_empty() {
                String::new()
            } else {
                format!("{stripped}; ")
            };
            return RunPlan {
                preamble: Vec::new(),
                final_cmd: wrap_powershell_command(&body, token),
                start_marker,
                end_prefix,
            };
        }

        let body = command.trim_end().replace("\r\n", "\n");
        let encoded = BASE64_STANDARD.encode(body.as_bytes());
        // PowerShell 5.1 的 PSReadLine 在收到 \n 时会错乱进入多行编辑模式，
        // 通过 Base64 + ScriptBlock dot-source 转为纯 ASCII 并在当前作用域持久化执行。
        if encoded.len() <= BASE64_CHUNK_CHARS {
            let decode_body = format!(
                ". ([ScriptBlock]::Create(\
                 [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}')))); "
            );
            return RunPlan {
                preamble: Vec::new(),
                final_cmd: wrap_powershell_command(&decode_body, token),
                start_marker,
                end_prefix,
            };
        }

        let mut preamble = Vec::new();
        for (idx, chunk_bytes) in encoded.as_bytes().chunks(BASE64_CHUNK_CHARS).enumerate() {
            let chunk = std::str::from_utf8(chunk_bytes).unwrap_or_default();
            let ack = format!("__GTMCP_K_{token}_{idx}__");
            let assign = if idx == 0 {
                format!("$__gtm_b='{chunk}'")
            } else {
                format!("$__gtm_b+='{chunk}'")
            };
            preamble.push((
                format!("{assign}; '__GTMCP_K_'+'{token}'+'_{idx}__'\r"),
                ack,
            ));
        }
        let decode_body = ". ([ScriptBlock]::Create(\
            [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($__gtm_b)))); \
            Remove-Variable __gtm_b -ErrorAction SilentlyContinue; ";
        return RunPlan {
            preamble,
            final_cmd: wrap_powershell_command(decode_body, token),
            start_marker,
            end_prefix,
        };
    }

    let stripped = command.trim();
    if !stripped.contains('\n')
        && !stripped.contains('\t')
        && !stripped.contains('#')
        && !stripped.ends_with('&')
        && !stripped.ends_with('\\')
        && stripped.len() <= MAX_SINGLE_LINE_BYTES
    {
        let body = stripped.trim_end_matches(';').trim_end();
        return RunPlan {
            preamble: Vec::new(),
            final_cmd: wrap_posix_command(body, token),
            start_marker,
            end_prefix,
        };
    }

    let body = command.trim_end_matches(['\r', '\n']).replace("\r\n", "\n");
    if body.trim().is_empty() {
        return RunPlan {
            preamble: Vec::new(),
            final_cmd: wrap_posix_command("", token),
            start_marker,
            end_prefix,
        };
    }

    let encoded = BASE64_STANDARD.encode(format!("{body}\n").as_bytes());
    // 通过 Base64 + eval 在当前 Shell 作用域无损执行，避开交互式 readline/zle
    // 对 Tab 补全、多行 PS2 提示符切换丢字节、注释截断与 url-quote-magic 的干扰；
    // 超过单行阈值时拆分为带逐片 ACK 握手的定长赋值行，彻底避免触碰内核 PTY 缓冲上限。
    if encoded.len() <= BASE64_CHUNK_CHARS {
        return RunPlan {
            preamble: Vec::new(),
            final_cmd: posix_decode_eval_command(&format!("'{encoded}'"), token, ""),
            start_marker,
            end_prefix,
        };
    }

    let mut preamble = Vec::new();
    for (idx, chunk_bytes) in encoded.as_bytes().chunks(BASE64_CHUNK_CHARS).enumerate() {
        let chunk = std::str::from_utf8(chunk_bytes).unwrap_or_default();
        let ack = format!("__GTMCP_K_{token}_{idx}__");
        let assign = if idx == 0 {
            format!("__gtm_b='{chunk}'")
        } else {
            format!("__gtm_b=\"${{__gtm_b}}\"'{chunk}'")
        };
        let step_cmd =
            format!("{assign}; printf '\\n%s%s%s\\n' '__GTMCP_K_' '{token}' '_{idx}__'\r");
        preamble.push((step_cmd, ack));
    }
    let final_cmd = posix_decode_eval_command("\"$__gtm_b\"", token, "unset __gtm_b; ");
    RunPlan {
        preamble,
        final_cmd,
        start_marker,
        end_prefix,
    }
}

/// 从清洗后的输出中截取开始哨兵与结束哨兵之间的真实命令输出。
fn extract_body_between_markers(
    cleaned_text: &str,
    start_pattern: &Regex,
    end_start_byte: usize,
) -> String {
    let prefix_text = &cleaned_text[..end_start_byte];
    let body = match start_pattern.find_iter(prefix_text).last() {
        Some(last_start) => &prefix_text[last_start.end()..],
        None => prefix_text,
    };
    let body = body.strip_prefix('\n').unwrap_or(body);
    let body = body.strip_suffix('\n').unwrap_or(body);
    body.to_owned()
}

/// 编译多行模式正则表达式。
fn compile_multiline_regex(pattern: &str, err_prefix: &str) -> Result<Regex, SessionError> {
    RegexBuilder::new(pattern)
        .multi_line(true)
        .build()
        .map_err(|err| SessionError::InvalidInput(format!("{err_prefix}：{err}")))
}

/// 会话可变缓冲区与状态机（受短临界区同步锁保护，不跨 `.await` 持有）。
struct SessionState {
    buffer: String,
    buffer_chars: usize,
    base_offset: usize,
    read_cursor: usize,
    read_cursor_row: Option<usize>,
    unread_truncated: bool,
    cursor_row: Option<usize>,
    cursor_esc_tail: String,
    max_buffer_chars: usize,
    rows: u16,
    cols: u16,
    ready: bool,
    startup_warning: Option<String>,
    ps_initialized: bool,
    eof: bool,
    closed: bool,
    exit_code: Option<i64>,
    last_active_at: String,
    event_seq: u64,
}

/// 缓冲区原子快照，用于确保消费读指针只推进到本次实际读取的边界并感知环形缓冲裁剪。
struct BufferSnapshot {
    text: String,
    end_offset: usize,
    end_cursor_row: Option<usize>,
    buffer_truncated: bool,
}

impl SessionState {
    /// 创建初始会话状态。
    fn new(rows: u16, cols: u16, max_buffer_chars: usize, created_at: String) -> Self {
        Self {
            buffer: String::new(),
            buffer_chars: 0,
            base_offset: 0,
            read_cursor: 0,
            read_cursor_row: None,
            unread_truncated: false,
            cursor_row: None,
            cursor_esc_tail: String::new(),
            max_buffer_chars,
            rows,
            cols,
            ready: false,
            startup_warning: None,
            ps_initialized: false,
            eof: false,
            closed: false,
            exit_code: None,
            last_active_at: created_at,
            event_seq: 0,
        }
    }

    /// 返回自会话启动以来累计解码的总 Unicode 字符数（逻辑单调游标）。
    fn total_chars(&self) -> usize {
        self.base_offset + self.buffer_chars
    }

    /// 将读指针与对应的逻辑光标行号推进至当前缓冲区末尾。
    fn sync_read_cursor(&mut self) {
        self.read_cursor = self.total_chars();
        self.read_cursor_row = self.cursor_row;
        self.unread_truncated = false;
    }

    /// 将读指针推进至指定快照消费终点，绝不吞掉快照之后并发到达的新数据。
    /// 若消费终点已落入环形缓冲裁剪区之前，说明仍有未消费数据丢失，需保留 `unread_truncated` 留待下次读取报告。
    fn advance_read_cursor_to(&mut self, offset: usize, cursor_row: Option<usize>) {
        if offset < self.base_offset {
            self.read_cursor = self.base_offset;
            self.read_cursor_row = None;
            self.unread_truncated = true;
        } else {
            self.read_cursor = offset;
            self.read_cursor_row = cursor_row;
            self.unread_truncated = false;
        }
    }

    /// 原子抓取从 `offset` 至当前缓冲区末尾的快照，并同步记录消费终点与是否发生过环形缓冲裁剪。
    fn snapshot_from(&self, offset: usize) -> BufferSnapshot {
        BufferSnapshot {
            text: self.slice_from(offset),
            end_offset: self.total_chars(),
            end_cursor_row: self.cursor_row,
            buffer_truncated: offset < self.base_offset,
        }
    }

    /// 按逻辑 Unicode 字符偏移返回缓冲区切片，尾部切片走反向索引确保 $O(\text{tail})$ 复杂度。
    fn slice_from(&self, offset: usize) -> String {
        if offset <= self.base_offset {
            return self.buffer.clone();
        }
        let rel_chars = offset - self.base_offset;
        if rel_chars >= self.buffer_chars {
            return String::new();
        }
        let from_end = self.buffer_chars - rel_chars;
        let byte_start = if from_end < rel_chars {
            self.buffer
                .char_indices()
                .rev()
                .nth(from_end - 1)
                .map_or(0, |(idx, _)| idx)
        } else {
            self.buffer
                .char_indices()
                .nth(rel_chars)
                .map_or(self.buffer.len(), |(idx, _)| idx)
        };
        self.buffer[byte_start..].to_owned()
    }

    /// 追加解码后的文本并按 Unicode 字符上限安全裁剪旧前缀，同时推进逻辑光标行号。
    fn append_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let (next_row, next_tail) = advance_cursor_row(
            text,
            self.cursor_row,
            Some(usize::from(self.rows)),
            Some(usize::from(self.cols)),
            &self.cursor_esc_tail,
        );
        self.cursor_row = next_row;
        self.cursor_esc_tail = next_tail;

        let added_chars = text.chars().count();
        self.buffer.push_str(text);
        self.buffer_chars += added_chars;

        if self.buffer_chars > self.max_buffer_chars {
            let overflow = self.buffer_chars - self.max_buffer_chars;
            let byte_cut = self
                .buffer
                .char_indices()
                .nth(overflow)
                .map_or(self.buffer.len(), |(idx, _)| idx);
            self.buffer.drain(..byte_cut);
            self.buffer_chars -= overflow;
            self.base_offset += overflow;
            if self.read_cursor < self.base_offset {
                self.read_cursor = self.base_offset;
                self.read_cursor_row = None;
                self.unread_truncated = true;
            }
        }
        self.last_active_at = utc_now_iso();
        self.event_seq = self.event_seq.wrapping_add(1);
    }
}

#[cfg(all(test, unix))]
type CleanHookFn = Arc<
    dyn Fn(&str, bool, bool, Option<usize>, Option<usize>, Option<usize>) -> String + Send + Sync,
>;

type PtyWriterSlot = Arc<AsyncMutex<Option<Box<dyn Write + Send>>>>;
type PtyChildSlot = Arc<Mutex<Option<Box<dyn Child + Send + Sync>>>>;
type PtyMasterSlot = Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>;

/// 单个事件驱动的持久 PTY 会话。
pub struct PtySession {
    pub session_id: String,
    name: Option<String>,
    command: String,
    shell: ShellKind,
    cols: u16,
    rows: u16,
    cwd: Option<String>,
    env: Option<HashMap<String, String>>,
    created_at: String,
    pid: Mutex<i64>,
    state: Arc<Mutex<SessionState>>,
    data_notify: Arc<Notify>,
    op_lock: AsyncMutex<()>,
    close_lock: AsyncMutex<()>,
    child: PtyChildSlot,
    master: PtyMasterSlot,
    writer: PtyWriterSlot,
    #[cfg(all(test, unix))]
    clean_hook: Mutex<Option<CleanHookFn>>,
    #[cfg(all(test, unix))]
    fail_next_close: std::sync::atomic::AtomicBool,
}

impl PtySession {
    /// 构造未启动的新会话实例。
    #[allow(clippy::too_many_arguments)]
    fn new(
        session_id: String,
        command: String,
        name: Option<String>,
        shell: ShellKind,
        cols: u16,
        rows: u16,
        cwd: Option<String>,
        env: Option<HashMap<String, String>>,
        max_buffer_chars: usize,
    ) -> Self {
        let created_at = utc_now_iso();
        let state = SessionState::new(rows, cols, max_buffer_chars, created_at.clone());
        Self {
            session_id,
            name,
            command,
            shell,
            cols,
            rows,
            cwd,
            env,
            created_at,
            pid: Mutex::new(-1),
            state: Arc::new(Mutex::new(state)),
            data_notify: Arc::new(Notify::new()),
            op_lock: AsyncMutex::new(()),
            close_lock: AsyncMutex::new(()),
            child: Arc::new(Mutex::new(None)),
            master: Arc::new(Mutex::new(None)),
            writer: Arc::new(AsyncMutex::new(None)),
            #[cfg(all(test, unix))]
            clean_hook: Mutex::new(None),
            #[cfg(all(test, unix))]
            fail_next_close: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// 执行终端输出清洗（测试模式下支持注入计数包装函数）。
    fn clean_output(
        &self,
        text: &str,
        strip_ansi: bool,
        fold_cr: bool,
        initial_row: Option<usize>,
    ) -> String {
        let rows = Some(usize::from(self.rows));
        let cols = Some(usize::from(self.cols));
        #[cfg(all(test, unix))]
        {
            let hook = lock_unpoison(&self.clean_hook).clone();
            if let Some(func) = hook {
                return func(text, strip_ansi, fold_cr, initial_row, rows, cols);
            }
        }
        clean_terminal_output(text, strip_ansi, fold_cr, initial_row, rows, cols)
    }

    #[cfg(all(test, unix))]
    fn set_clean_hook(&self, hook: CleanHookFn) {
        *lock_unpoison(&self.clean_hook) = Some(hook);
    }

    #[cfg(all(test, unix))]
    fn set_fail_next_close(&self, fail: bool) {
        self.fail_next_close
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    /// 拉起跨平台 PTY 子进程并启动后台增量 UTF-8 读取线程。
    async fn start(&self) -> Result<(), SessionError> {
        let mut argv = split_command_args(&self.command)?;
        if argv.is_empty() || argv[0].is_empty() {
            return Err(SessionError::InvalidInput("启动命令不能为空".to_owned()));
        }

        if let Some(ref env_map) = self.env {
            validate_env_map(env_map)?;
        }

        // 显式校验并规范化为绝对工作目录，规避 portable-pty 回退 $HOME 或二次拼接相对 cwd。
        let effective_cwd = resolve_session_cwd(self.cwd.as_deref())?;
        // 含路径分隔符的相对可执行路径按目标 cwd 解析为绝对路径，防止 portable-pty 误走 PATH 或重复拼接 cwd。
        argv[0] = resolve_command_program(&argv[0], &effective_cwd);

        let rows = self.rows;
        let cols = self.cols;
        let extra_env = self.env.clone();

        let (child, master, mut reader, writer) = tokio::task::spawn_blocking(move || {
            let _spawn_guard = lock_unpoison(&PTY_SPAWN_LOCK);
            let pty_system = native_pty_system();
            let pair = pty_system
                .openpty(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|err| SessionError::Runtime(format!("创建 PTY 失败：{err}")))?;

            let mut cmd = CommandBuilder::from_argv(argv.into_iter().map(Into::into).collect());
            if cmd.get_env("TERM").is_none() {
                cmd.env("TERM", "xterm-256color");
            }
            cmd.env("COLUMNS", cols.to_string());
            cmd.env("LINES", rows.to_string());
            if cmd.get_env("PAGER").is_none() {
                cmd.env("PAGER", "cat");
            }
            if cmd.get_env("GIT_PAGER").is_none() {
                cmd.env("GIT_PAGER", "cat");
            }
            if let Some(ref env_map) = extra_env {
                for (key, value) in env_map {
                    cmd.env(key, value);
                }
            }
            cmd.cwd(&effective_cwd);

            let child = pair
                .slave
                .spawn_command(cmd)
                .map_err(|err| SessionError::Runtime(format!("启动子进程失败：{err}")))?;
            // 启动完成后立即释放父进程侧的 slave 句柄，确保子进程退出时读端能及时收到 EOF。
            drop(pair.slave);

            let reader = match pair.master.try_clone_reader() {
                Ok(reader) => reader,
                Err(err) => {
                    cleanup_spawned_child(child);
                    return Err(SessionError::Runtime(format!("克隆 PTY 读句柄失败：{err}")));
                }
            };
            let writer = match pair.master.take_writer() {
                Ok(writer) => writer,
                Err(err) => {
                    cleanup_spawned_child(child);
                    return Err(SessionError::Runtime(format!("获取 PTY 写句柄失败：{err}")));
                }
            };

            Ok::<_, SessionError>((child, pair.master, reader, writer))
        })
        .await
        .map_err(|err| SessionError::Runtime(format!("启动 PTY 任务异常终止：{err}")))??;

        let pid = child.process_id().map_or(-1, i64::from);
        *lock_unpoison(&self.pid) = pid;
        *lock_unpoison(&self.child) = Some(child);
        *lock_unpoison(&self.master) = Some(master);
        *self.writer.lock().await = Some(writer);

        let state_arc = Arc::clone(&self.state);
        let notify_arc = Arc::clone(&self.data_notify);
        let thread_name = format!("pty-reader-{}", self.session_id);
        #[cfg(windows)]
        let startup_writer = Arc::clone(&self.writer);

        if let Err(err) = std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                #[cfg(windows)]
                let mut reader = {
                    let prefix = conpty_startup_prefix(&mut reader, |response| {
                        let mut guard = startup_writer.blocking_lock();
                        let out = guard.as_mut().ok_or(std::io::ErrorKind::BrokenPipe)?;
                        out.write_all(response)?;
                        out.flush()
                    });
                    std::io::Cursor::new(prefix).chain(reader)
                };
                let mut decoder = IncrementalUtf8Decoder::new();
                let mut buf = [0u8; READ_CHUNK_BYTES];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let decoded = decoder.decode(&buf[..n]);
                            if !decoded.is_empty() {
                                {
                                    let mut state = lock_unpoison(&state_arc);
                                    state.append_text(&decoded);
                                }
                                notify_arc.notify_waiters();
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                let tail = decoder.finish();
                {
                    let mut state = lock_unpoison(&state_arc);
                    if !tail.is_empty() {
                        state.append_text(&tail);
                    }
                    if !state.eof {
                        state.eof = true;
                        state.event_seq = state.event_seq.wrapping_add(1);
                    }
                }
                notify_arc.notify_waiters();
            })
        {
            let child_opt = lock_unpoison(&self.child).take();
            let master_opt = lock_unpoison(&self.master).take();
            let writer_arc = Arc::clone(&self.writer);
            let _ = tokio::task::spawn_blocking(move || {
                if let Some(child) = child_opt {
                    cleanup_spawned_child(child);
                }
                drop(master_opt);
                *writer_arc.blocking_lock() = None;
            })
            .await;
            return Err(SessionError::Runtime(format!(
                "启动 PTY 读取线程失败：{err}"
            )));
        }

        Ok(())
    }

    /// 非阻塞轮询子进程退出码并缓存至状态对象（绝不嵌套持锁）。
    fn poll_exit_code(&self) -> Option<i64> {
        {
            let state = lock_unpoison(&self.state);
            if let Some(code) = state.exit_code {
                return Some(code);
            }
        }
        let polled = {
            let mut child_guard = lock_unpoison(&self.child);
            match child_guard.as_mut() {
                Some(child) => match child.try_wait() {
                    Ok(Some(status)) => Some(pty_exit_status_to_i64(&status)),
                    _ => None,
                },
                None => None,
            }
        };
        if let Some(code) = polled {
            let mut state = lock_unpoison(&self.state);
            state.exit_code = Some(code);
        }
        polled
    }

    /// 判断子进程当前是否仍在运行（同步辅助）。
    fn is_alive_sync(&self) -> bool {
        if self.poll_exit_code().is_some() {
            return false;
        }
        let has_child = lock_unpoison(&self.child).is_some();
        let closed = lock_unpoison(&self.state).closed;
        has_child && !closed
    }

    /// 标记读端 EOF 并唤醒全部等待者。
    fn mark_eof(&self) {
        let should_notify = {
            let mut state = lock_unpoison(&self.state);
            if state.eof {
                false
            } else {
                state.eof = true;
                state.event_seq = state.event_seq.wrapping_add(1);
                true
            }
        };
        if should_notify {
            self.data_notify.notify_waiters();
        }
    }

    /// 将读指针同步至缓冲区末尾。
    fn sync_read_cursor(&self) {
        lock_unpoison(&self.state).sync_read_cursor();
    }

    /// 通过 `spawn_blocking` 按 512 字节分块向 PTY 写入完整字节流并及时 flush。
    async fn write_all(&self, data: &[u8]) -> Result<(), SessionError> {
        {
            let state = lock_unpoison(&self.state);
            if state.closed || state.eof {
                return Err(SessionError::Runtime(format!(
                    "会话 {} 已关闭，无法写入输入",
                    self.session_id
                )));
            }
        }

        let payload = data.to_vec();
        let writer = Arc::clone(&self.writer);
        let session_id = self.session_id.clone();

        let write_result = tokio::task::spawn_blocking(move || -> Result<(), std::io::Error> {
            let mut guard = writer.blocking_lock();
            let Some(ref mut writer_handle) = *guard else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    format!("会话 {session_id} 已关闭，无法写入输入"),
                ));
            };
            for chunk in payload.chunks(WRITE_CHUNK_BYTES) {
                writer_handle.write_all(chunk)?;
                writer_handle.flush()?;
            }
            Ok(())
        })
        .await
        .map_err(|err| SessionError::Runtime(format!("PTY 写入任务异常终止：{err}")))?;

        if let Err(err) = write_result {
            if matches!(
                err.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
            ) || is_pty_eof_error(&err)
            {
                self.mark_eof();
                return Err(SessionError::Runtime(format!(
                    "会话 {} 已断开，无法写入输入",
                    self.session_id
                )));
            }
            return Err(SessionError::Io(err));
        }

        lock_unpoison(&self.state).last_active_at = utc_now_iso();
        Ok(())
    }

    /// 基于事件版本号与 `Notify::enable()` 等待新数据或 EOF，彻底杜绝多线程竞态丢唤醒。
    async fn wait_for_new_data_since(&self, seen_seq: u64, remaining: Duration) -> bool {
        if remaining.is_zero() {
            return false;
        }
        let notified = self.data_notify.notified();
        tokio::pin!(notified);
        // 必须在检查版本号前先注册等待者，防止读线程恰好在检查后唤醒导致永久漏接。
        notified.as_mut().enable();

        {
            let state = lock_unpoison(&self.state);
            if state.event_seq != seen_seq || state.eof {
                return true;
            }
        }

        tokio::time::timeout(remaining, notified).await.is_ok()
    }

    /// 等待输出持续静默达到 `settle_dur`，或耗尽总截止时间 `deadline`。
    ///
    /// 输出已落稳或遇到 EOF 返回 `true`；在持续输出期间耗尽总截止时间返回 `false`。
    async fn wait_for_settle(&self, deadline: Instant, settle_dur: Duration) -> bool {
        if settle_dur.is_zero() {
            return true;
        }
        loop {
            let (before_total, is_eof, seen_seq) = {
                let state = lock_unpoison(&self.state);
                (state.total_chars(), state.eof, state.event_seq)
            };
            if is_eof {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining_total = deadline.saturating_duration_since(now);
            let wait_window = settle_dur.min(remaining_total);
            let got_event = self.wait_for_new_data_since(seen_seq, wait_window).await;
            if !got_event {
                return Instant::now() < deadline || remaining_total >= settle_dur;
            }
            let (after_total, after_eof) = {
                let state = lock_unpoison(&self.state);
                (state.total_chars(), state.eof)
            };
            if after_total == before_total && after_eof {
                return true;
            }
        }
    }

    /// 在 PTY 收到 EOF 后短暂轮询等待子进程回收，确保 `alive` 与 `exit_code` 准确。
    async fn wait_exit_code_briefly(&self, max_wait: Duration) {
        let deadline = Instant::now() + max_wait;
        while self.poll_exit_code().is_none() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// 在 PowerShell 会话首次结构化执行前延迟关闭 PSReadLine 历史持久化与预测联想。
    async fn ensure_powershell_initialized(&self, deadline: Instant) -> Result<(), SessionError> {
        let init_start = {
            let state = lock_unpoison(&self.state);
            if state.ps_initialized {
                return Ok(());
            }
            state.total_chars()
        };

        let init_payload = format!("{POWERSHELL_INIT_COMMAND}\r");
        self.write_all(init_payload.as_bytes()).await?;

        let init_deadline = deadline.min(Instant::now() + Duration::from_secs(2));
        loop {
            let (current_total, is_eof, seen_seq) = {
                let state = lock_unpoison(&self.state);
                (state.total_chars(), state.eof, state.event_seq)
            };
            if current_total > init_start || is_eof {
                break;
            }
            let remaining = init_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            self.wait_for_new_data_since(seen_seq, remaining).await;
        }

        let (after_total, is_eof) = {
            let state = lock_unpoison(&self.state);
            (state.total_chars(), state.eof)
        };
        if after_total > init_start && !is_eof {
            self.wait_for_settle(init_deadline, Duration::from_millis(200))
                .await;
        }

        {
            let mut state = lock_unpoison(&self.state);
            if !state.eof {
                state.ps_initialized = true;
            }
            state.sync_read_cursor();
        }
        Ok(())
    }

    /// 等待新开启的会话进入就绪状态，并返回清洗后的初始输出与就绪标记。
    async fn wait_ready(
        &self,
        wait_for: Option<&str>,
        ready_timeout: f64,
        settle_ms: u64,
        max_chars: usize,
    ) -> Result<(String, bool), SessionError> {
        let compiled_wait_for = match wait_for {
            Some(pattern) => Some(compile_multiline_regex(pattern, "无效的 wait_for 正则")?),
            None => None,
        };

        let _guard = self.op_lock.lock().await;
        let timeout_dur = duration_from_secs_clamped(ready_timeout, 0.0);
        let deadline = Instant::now() + timeout_dur;
        let settle_dur = Duration::from_millis(settle_ms);
        let mut ready = false;

        if let Some(ref pattern) = compiled_wait_for {
            loop {
                let (raw, is_eof, seen_seq) = {
                    let state = lock_unpoison(&self.state);
                    (state.slice_from(0), state.eof, state.event_seq)
                };
                let cleaned = self.clean_output(&raw, true, true, None);
                if pattern.is_match(&cleaned) {
                    ready = true;
                    if !settle_dur.is_zero() {
                        let brief_settle = settle_dur.min(Duration::from_millis(150));
                        let settle_deadline = deadline.min(Instant::now() + brief_settle);
                        self.wait_for_settle(settle_deadline, brief_settle).await;
                    }
                    break;
                }
                if is_eof {
                    break;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                self.wait_for_new_data_since(seen_seq, remaining).await;
            }
        } else if !timeout_dur.is_zero() && !settle_dur.is_zero() {
            loop {
                let (raw, is_eof, seen_seq) = {
                    let state = lock_unpoison(&self.state);
                    (state.slice_from(0), state.eof, state.event_seq)
                };
                // 跳过纯不可见控制序列（如 ConPTY 握手后发出的模式切换与窗口标题 ANSI 序列），
                // 避免在慢速启动或静默挂起会话中提前误判 ready=true 并返回空 initial_output。
                if !raw.is_empty() && !self.clean_output(&raw, true, true, None).trim().is_empty() {
                    ready = true;
                    break;
                }
                if is_eof {
                    break;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                self.wait_for_new_data_since(seen_seq, remaining).await;
            }
            if ready && !lock_unpoison(&self.state).eof {
                self.wait_for_settle(deadline, settle_dur).await;
            }
        } else {
            let is_eof = lock_unpoison(&self.state).eof;
            ready = self.is_alive_sync() && !is_eof;
        }

        if lock_unpoison(&self.state).eof {
            self.wait_exit_code_briefly(Duration::from_millis(150))
                .await;
        }

        let is_alive = self.is_alive_sync();
        let exit_code = self.poll_exit_code();
        let (snap, is_eof) = {
            let state = lock_unpoison(&self.state);
            (state.snapshot_from(0), state.eof)
        };
        if is_eof || !is_alive {
            ready = false;
        }

        let output = self.clean_output(&snap.text, true, true, None);
        let warning = if !is_alive || is_eof {
            let code_desc = match exit_code {
                Some(code) => format!("退出码 {code}"),
                None => "已断开".to_owned(),
            };
            Some(format!(
                "会话进程已提前退出（{code_desc}），连接可能失败；\
                 请检查 initial_output 后调用 session_close 清理。"
            ))
        } else if !ready {
            if wait_for.is_some() {
                Some(format!(
                    "等待 {ready_timeout}s 后未匹配到就绪条件 wait_for；\
                     请检查 initial_output，或通过 session_interact 继续观察与交互。"
                ))
            } else if output.trim().is_empty() {
                Some(format!(
                    "等待 {ready_timeout}s 后未收到任何输出，\
                     疑似目标主机不可达、连接挂起或正在等待无回显输入；\
                     请先排查或使用 session_interact 观察，勿直接执行 session_run。"
                ))
            } else {
                Some(format!(
                    "等待 {ready_timeout}s 后会话仍未就绪；\
                     请检查 initial_output 或使用 session_interact 排查。"
                ))
            }
        } else {
            None
        };

        {
            let mut state = lock_unpoison(&self.state);
            state.ready = ready;
            state.startup_warning = warning;
            state.advance_read_cursor_to(snap.end_offset, snap.end_cursor_row);
        }

        let (truncated_output, _) = truncate_output(&output, max_chars);
        Ok((truncated_output, ready))
    }

    /// 在持久会话中结构化执行命令并提取真实退出码。
    pub async fn run(&self, command: &str, options: RunOptions) -> Result<RunResult, SessionError> {
        let _guard = self.op_lock.lock().await;

        let is_alive = self.is_alive_sync();
        let current_exit = self.poll_exit_code();
        {
            let state = lock_unpoison(&self.state);
            if state.closed || state.eof || !is_alive {
                let code_desc = current_exit
                    .map(|code| format!("（退出码 {code}）"))
                    .unwrap_or_default();
                return Err(SessionError::Runtime(format!(
                    "会话 {} 已结束{code_desc}，无法执行命令",
                    self.session_id
                )));
            }
            if !state.ready && !options.force {
                return Err(SessionError::Runtime(format!(
                    "会话 {} 尚未就绪（可能连接挂起或正在等待登录交互），\
                     已拒绝直接执行命令；请先用 session_interact 检查或完成登录，\
                     或在确认远端已可用时传 force=True 强制执行",
                    self.session_id
                )));
            }
        }

        let started = Instant::now();
        let deadline = started + duration_from_secs_clamped(options.timeout, 0.1);
        let effective_shell = options.shell.unwrap_or(self.shell);

        if effective_shell == ShellKind::Powershell {
            self.ensure_powershell_initialized(deadline).await?;
            if lock_unpoison(&self.state).eof {
                self.sync_read_cursor();
                return Ok(RunResult {
                    session_id: self.session_id.clone(),
                    output: String::new(),
                    exit_code: None,
                    timed_out: false,
                    truncated: false,
                    duration_ms: started.elapsed().as_millis() as u64,
                });
            }
        }

        let token = random_hex(6);
        let plan = build_run_plan(command, &token, effective_shell);
        let start_pattern = compile_multiline_regex(
            &format!(r"(?:^[ \t]*)?{}[ \t]*", regex::escape(&plan.start_marker)),
            "编译开始哨兵正则失败",
        )?;
        let end_pattern = compile_multiline_regex(
            &format!(
                r"(?:^[ \t]*)?{}:(-?\d+)__[ \t]*",
                regex::escape(&plan.end_prefix)
            ),
            "编译结束哨兵正则失败",
        )?;

        for (step_cmd, ack_marker) in &plan.preamble {
            let (step_start, step_cursor_row) = {
                let state = lock_unpoison(&self.state);
                (state.total_chars(), state.cursor_row)
            };
            let ack_pattern = compile_multiline_regex(
                &format!(r"(?:^[ \t]*)?{}[ \t]*", regex::escape(ack_marker)),
                "编译分片 ACK 正则失败",
            )?;
            self.write_all(step_cmd.as_bytes()).await?;
            let mut step_checked = step_start;

            loop {
                let (current_total, is_eof, seen_seq, step_raw) = {
                    let state = lock_unpoison(&self.state);
                    let cur = state.total_chars();
                    let raw = if cur > step_checked || state.eof {
                        Some(state.slice_from(step_start))
                    } else {
                        None
                    };
                    (cur, state.eof, state.event_seq, raw)
                };
                if let Some(raw) = step_raw {
                    step_checked = current_total;
                    if raw.contains(ack_marker.as_str()) {
                        let step_cleaned = self.clean_output(&raw, true, true, step_cursor_row);
                        if ack_pattern.is_match(&step_cleaned) {
                            break;
                        }
                    }
                }
                if is_eof {
                    self.sync_read_cursor();
                    return Ok(RunResult {
                        session_id: self.session_id.clone(),
                        output: String::new(),
                        exit_code: None,
                        timed_out: false,
                        truncated: false,
                        duration_ms: started.elapsed().as_millis() as u64,
                    });
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    self.sync_read_cursor();
                    return Ok(RunResult {
                        session_id: self.session_id.clone(),
                        output: String::new(),
                        exit_code: None,
                        timed_out: true,
                        truncated: false,
                        duration_ms: started.elapsed().as_millis() as u64,
                    });
                }
                self.wait_for_new_data_since(seen_seq, remaining).await;
            }
        }

        let (start_offset, start_cursor_row) = {
            let state = lock_unpoison(&self.state);
            (state.total_chars(), state.cursor_row)
        };
        self.write_all(plan.final_cmd.as_bytes()).await?;

        let mut exit_code: Option<i64> = None;
        let mut timed_out = false;
        let extracted: String;
        let consumed_end: (usize, Option<usize>);
        let buffer_truncated: bool;
        let mut last_checked_total = start_offset;
        let scan_overlap = 256usize.max(plan.end_prefix.len() + 128);

        loop {
            let (current_total, is_eof, seen_seq, recent_opt) = {
                let state = lock_unpoison(&self.state);
                let cur = state.total_chars();
                let recent = if cur > last_checked_total || state.eof {
                    let scan_start =
                        start_offset.max(last_checked_total.saturating_sub(scan_overlap));
                    Some(state.slice_from(scan_start))
                } else {
                    None
                };
                (cur, state.eof, state.event_seq, recent)
            };

            if let Some(recent) = recent_opt {
                last_checked_total = current_total;
                // 仅对新增尾部重叠窗口做轻量哨兵探测，命中后再对整段输出执行唯一一次全量清洗。
                if recent.contains(token.as_str()) {
                    let recent_cleaned = self.clean_output(&recent, true, true, None);
                    if end_pattern.is_match(&recent_cleaned) {
                        let snap = lock_unpoison(&self.state).snapshot_from(start_offset);
                        let cleaned = self.clean_output(&snap.text, true, true, start_cursor_row);
                        if let Some(captures) = end_pattern.captures(&cleaned)
                            && let (Some(end_match), Some(code_match)) =
                                (captures.get(0), captures.get(1))
                            && let Ok(parsed_code) = code_match.as_str().parse::<i64>()
                        {
                            exit_code = Some(parsed_code);
                            consumed_end = (snap.end_offset, snap.end_cursor_row);
                            buffer_truncated = snap.buffer_truncated;
                            extracted = if options.strip_ansi {
                                extract_body_between_markers(
                                    &cleaned,
                                    &start_pattern,
                                    end_match.start(),
                                )
                            } else {
                                let raw_norm = snap.text.replace("\r\n", "\n");
                                match end_pattern.find(&raw_norm) {
                                    Some(raw_end) => extract_body_between_markers(
                                        &raw_norm,
                                        &start_pattern,
                                        raw_end.start(),
                                    ),
                                    None => extract_body_between_markers(
                                        &cleaned,
                                        &start_pattern,
                                        end_match.start(),
                                    ),
                                }
                            };
                            break;
                        }
                    }
                }
            }

            if is_eof {
                let snap = lock_unpoison(&self.state).snapshot_from(start_offset);
                consumed_end = (snap.end_offset, snap.end_cursor_row);
                buffer_truncated = snap.buffer_truncated;
                let cleaned = self.clean_output(
                    &snap.text,
                    options.strip_ansi,
                    options.strip_ansi,
                    start_cursor_row,
                );
                if let Some(captures) = end_pattern.captures(&cleaned)
                    && let (Some(end_match), Some(code_match)) = (captures.get(0), captures.get(1))
                    && let Ok(parsed_code) = code_match.as_str().parse::<i64>()
                {
                    exit_code = Some(parsed_code);
                    extracted =
                        extract_body_between_markers(&cleaned, &start_pattern, end_match.start());
                } else {
                    extracted = cleaned;
                }
                break;
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                timed_out = true;
                let snap = lock_unpoison(&self.state).snapshot_from(start_offset);
                consumed_end = (snap.end_offset, snap.end_cursor_row);
                buffer_truncated = snap.buffer_truncated;
                let cleaned = self.clean_output(
                    &snap.text,
                    options.strip_ansi,
                    options.strip_ansi,
                    start_cursor_row,
                );
                extracted = match start_pattern.find_iter(&cleaned).last() {
                    Some(last_start) => cleaned[last_start.end()..]
                        .trim_start_matches('\n')
                        .to_owned(),
                    None => cleaned,
                };
                break;
            }

            self.wait_for_new_data_since(seen_seq, remaining).await;
        }

        let is_alive_after = self.is_alive_sync();
        {
            let mut state = lock_unpoison(&self.state);
            if exit_code.is_some() && is_alive_after && !state.eof {
                state.ready = true;
                state.startup_warning = None;
            }
            state.advance_read_cursor_to(consumed_end.0, consumed_end.1);
        }

        let (final_output, output_truncated) = truncate_output(&extracted, options.max_chars);
        let duration_ms = started.elapsed().as_millis() as u64;
        Ok(RunResult {
            session_id: self.session_id.clone(),
            output: final_output,
            exit_code,
            timed_out,
            truncated: buffer_truncated || output_truncated,
            duration_ms,
        })
    }

    /// 向持久会话写入交互输入并读取或等待输出。
    pub async fn interact(&self, options: InteractOptions) -> Result<InteractResult, SessionError> {
        if options.control_char.is_some()
            && (!options.input_text.is_empty() || options.append_newline)
        {
            return Err(SessionError::InvalidInput(
                "control_char 不能与 input_text 或 append_newline 同时使用".to_owned(),
            ));
        }

        let compiled_wait_for = match options.wait_for.as_deref() {
            Some(pattern) => Some(compile_multiline_regex(pattern, "无效的 wait_for 正则")?),
            None => None,
        };

        let _guard = self.op_lock.lock().await;
        let started = Instant::now();
        let deadline = started + duration_from_secs_clamped(options.timeout, 0.0);
        let has_input = options.control_char.is_some()
            || !options.input_text.is_empty()
            || options.append_newline;

        let (start_offset, start_cursor_row, prior_truncated) = if has_input {
            let snapshot = {
                let mut state = lock_unpoison(&self.state);
                if state.closed || state.eof {
                    return Err(SessionError::Runtime(format!(
                        "会话 {} 已结束，无法写入输入",
                        self.session_id
                    )));
                }
                state.unread_truncated = false;
                (state.total_chars(), state.cursor_row, false)
            };
            let payload_bytes = match options.control_char {
                Some(control_char) => control_char.as_bytes().to_vec(),
                None => {
                    if options.append_newline {
                        format!("{}\r", options.input_text).into_bytes()
                    } else {
                        options.input_text.as_bytes().to_vec()
                    }
                }
            };
            self.write_all(&payload_bytes).await?;
            snapshot
        } else {
            let mut state = lock_unpoison(&self.state);
            let was_truncated = std::mem::take(&mut state.unread_truncated);
            (state.read_cursor, state.read_cursor_row, was_truncated)
        };

        let mut matched = false;
        let mut match_text: Option<String> = None;
        let mut timed_out = false;
        let mut buffer_truncated = prior_truncated;
        let output_text: String;

        if let Some(ref pattern) = compiled_wait_for {
            let consumed_end: (usize, Option<usize>);
            loop {
                let (snap, is_eof, seen_seq) = {
                    let state = lock_unpoison(&self.state);
                    (
                        state.snapshot_from(start_offset),
                        state.eof,
                        state.event_seq,
                    )
                };
                let cleaned = self.clean_output(
                    &snap.text,
                    options.strip_ansi,
                    options.strip_ansi,
                    start_cursor_row,
                );
                if let Some(found) = pattern.find(&cleaned) {
                    matched = true;
                    match_text = Some(found.as_str().to_owned());
                    output_text = cleaned;
                    consumed_end = (snap.end_offset, snap.end_cursor_row);
                    buffer_truncated |= snap.buffer_truncated;
                    break;
                }
                if is_eof {
                    output_text = cleaned;
                    consumed_end = (snap.end_offset, snap.end_cursor_row);
                    buffer_truncated |= snap.buffer_truncated;
                    break;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    timed_out = true;
                    output_text = cleaned;
                    consumed_end = (snap.end_offset, snap.end_cursor_row);
                    buffer_truncated |= snap.buffer_truncated;
                    break;
                }
                self.wait_for_new_data_since(seen_seq, remaining).await;
            }
            let is_alive = self.is_alive_sync();
            {
                let mut state = lock_unpoison(&self.state);
                if matched && is_alive && !state.eof {
                    state.ready = true;
                    state.startup_warning = None;
                }
                state.advance_read_cursor_to(consumed_end.0, consumed_end.1);
            }
        } else if options.settle_ms > 0 {
            let settle_dur = Duration::from_millis(options.settle_ms);
            // 若尚无新输出，先在 timeout 内等待首批数据到达，再按 settle 窗口判定落稳。
            loop {
                let (current_total, is_eof, seen_seq) = {
                    let state = lock_unpoison(&self.state);
                    (state.total_chars(), state.eof, state.event_seq)
                };
                if current_total > start_offset || is_eof {
                    break;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    timed_out = true;
                    break;
                }
                self.wait_for_new_data_since(seen_seq, remaining).await;
            }
            let (current_total, is_eof) = {
                let state = lock_unpoison(&self.state);
                (state.total_chars(), state.eof)
            };
            if current_total > start_offset && !is_eof {
                let settled = self.wait_for_settle(deadline, settle_dur).await;
                if !settled {
                    timed_out = true;
                }
            }
            let snap = lock_unpoison(&self.state).snapshot_from(start_offset);
            buffer_truncated |= snap.buffer_truncated;
            output_text = self.clean_output(
                &snap.text,
                options.strip_ansi,
                options.strip_ansi,
                start_cursor_row,
            );
            lock_unpoison(&self.state).advance_read_cursor_to(snap.end_offset, snap.end_cursor_row);
        } else if has_input {
            // 发完即返且不等待时保留读指针在发输入前，留给后续读取完整消费响应。
            output_text = String::new();
            let mut state = lock_unpoison(&self.state);
            state.advance_read_cursor_to(start_offset, start_cursor_row);
        } else {
            let snap = lock_unpoison(&self.state).snapshot_from(start_offset);
            buffer_truncated |= snap.buffer_truncated;
            output_text = self.clean_output(
                &snap.text,
                options.strip_ansi,
                options.strip_ansi,
                start_cursor_row,
            );
            lock_unpoison(&self.state).advance_read_cursor_to(snap.end_offset, snap.end_cursor_row);
        }

        // 仅当流已到达 EOF 且缓冲区中不再存在尚未消费的尾部数据时才报告 eof=true，
        // 避免清洗快照期间新到达的尾块在客户端看到 eof=true 后被放弃续读。
        let eof = {
            let state = lock_unpoison(&self.state);
            state.eof && state.read_cursor >= state.total_chars()
        };
        let (final_output, output_truncated) = truncate_output(&output_text, options.max_chars);
        let duration_ms = started.elapsed().as_millis() as u64;
        Ok(InteractResult {
            session_id: self.session_id.clone(),
            output: final_output,
            matched,
            match_text,
            timed_out,
            eof,
            truncated: buffer_truncated || output_truncated,
            duration_ms,
        })
    }

    /// 构造当前会话的状态快照。
    pub async fn info(&self) -> SessionInfo {
        let exit_code = self.poll_exit_code();
        let alive = self.is_alive_sync();
        let pid = *lock_unpoison(&self.pid);
        let state = lock_unpoison(&self.state);
        let ready = state.ready && alive && !state.eof && !state.closed;
        SessionInfo {
            session_id: self.session_id.clone(),
            name: self.name.clone(),
            command: self.command.clone(),
            shell: self.shell,
            alive,
            ready,
            exit_code,
            pid,
            cols: self.cols,
            rows: self.rows,
            created_at: self.created_at.clone(),
            last_active_at: state.last_active_at.clone(),
            buffer_chars: state.buffer_chars,
            startup_warning: state.startup_warning.clone(),
        }
    }

    /// 判断子进程是否仍在运行。
    pub async fn alive(&self) -> bool {
        self.is_alive_sync()
    }

    /// 判断会话是否处于已就绪状态。
    pub async fn ready(&self) -> bool {
        let alive = self.is_alive_sync();
        let state = lock_unpoison(&self.state);
        state.ready && alive && !state.eof && !state.closed
    }

    /// 返回子进程退出码，未退出时为 None。
    pub async fn exit_code(&self) -> Option<i64> {
        self.poll_exit_code()
    }

    /// 优雅关闭 PTY 会话并彻底清理子进程组。
    pub async fn close(&self) -> Result<Option<i64>, SessionError> {
        #[cfg(all(test, unix))]
        if self
            .fail_next_close
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(SessionError::Runtime("boom".to_owned()));
        }

        let _close_guard = self.close_lock.lock().await;
        let was_ready = {
            let mut state = lock_unpoison(&self.state);
            if state.closed {
                drop(state);
                return Ok(self.poll_exit_code());
            }
            state.closed = true;
            state.ready
        };

        let is_alive = self.poll_exit_code().is_none() && lock_unpoison(&self.child).is_some();
        let is_idle = self.op_lock.try_lock().is_ok();

        // 空闲且已就绪的会话先尝试优雅退出，减少 SSH 直接强杀导致的 255 退出码。
        if is_alive && was_ready && is_idle {
            let (exit_payload, grace_seconds): (&[u8], f64) = match self.shell {
                ShellKind::Posix => (ControlChar::D.as_bytes(), POSIX_CLOSE_GRACE_SECONDS),
                ShellKind::Powershell => (b"exit\r", POWERSHELL_CLOSE_GRACE_SECONDS),
            };
            let grace_dur = Duration::from_secs_f64(grace_seconds);
            let payload_vec = exit_payload.to_vec();
            let writer = Arc::clone(&self.writer);
            let graceful_write = tokio::task::spawn_blocking(move || {
                let mut guard = writer.blocking_lock();
                if let Some(ref mut writer_handle) = *guard {
                    let _ = writer_handle.write_all(&payload_vec);
                    let _ = writer_handle.flush();
                }
            });
            let _ = tokio::time::timeout(grace_dur, graceful_write).await;

            let grace_deadline = Instant::now() + grace_dur;
            while self.poll_exit_code().is_none() && Instant::now() < grace_deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        // 强清路径中先终止并回收子进程及同进程组后代，再在阻塞线程池释放 master/writer，
        // 避免 portable-pty 的 UnixMasterWriter::drop 向未就绪或挂起会话注入 \n\x04 或阻塞 Tokio 线程。
        #[cfg(unix)]
        {
            let pid = *lock_unpoison(&self.pid);
            let main_alive =
                self.poll_exit_code().is_none() && lock_unpoison(&self.child).is_some();
            if main_alive || process_group_exists(pid) {
                if !send_signal_to_process_group(pid, libc::SIGTERM) {
                    let killer_opt = lock_unpoison(&self.child)
                        .as_ref()
                        .map(|child| child.clone_killer());
                    if let Some(mut killer) = killer_opt {
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = killer.kill();
                        })
                        .await;
                    }
                }

                let wait_limit = if main_alive { 1500 } else { 200 };
                let wait_deadline = Instant::now() + Duration::from_millis(wait_limit);
                while (self.poll_exit_code().is_none() || process_group_exists(pid))
                    && Instant::now() < wait_deadline
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }

                if self.poll_exit_code().is_none() || process_group_exists(pid) {
                    let _ = send_signal_to_process_group(pid, libc::SIGKILL);
                    if self.poll_exit_code().is_none() {
                        let child_opt = lock_unpoison(&self.child).take();
                        if let Some(mut child) = child_opt {
                            let wait_task = tokio::task::spawn_blocking(move || {
                                let _ = child.kill();
                                child.wait()
                            });
                            if let Ok(Ok(Ok(status))) =
                                tokio::time::timeout(Duration::from_secs(2), wait_task).await
                            {
                                lock_unpoison(&self.state).exit_code =
                                    Some(pty_exit_status_to_i64(&status));
                            }
                        }
                    }
                }
            }
        }

        #[cfg(not(unix))]
        if self.poll_exit_code().is_none() && lock_unpoison(&self.child).is_some() {
            let child_opt = lock_unpoison(&self.child).take();
            if let Some(mut child) = child_opt {
                let wait_task = tokio::task::spawn_blocking(move || {
                    let _ = child.kill();
                    child.wait()
                });
                if let Ok(Ok(Ok(status))) =
                    tokio::time::timeout(Duration::from_secs(2), wait_task).await
                {
                    lock_unpoison(&self.state).exit_code = Some(pty_exit_status_to_i64(&status));
                }
            }
        }

        // 在阻塞线程池带超时释放 master 与 writer，既避免阻塞事件循环又防脱组孙进程长期占用导致死锁。
        let master_opt = lock_unpoison(&self.master).take();
        let writer_arc = Arc::clone(&self.writer);
        let release_task = tokio::task::spawn_blocking(move || {
            drop(master_opt);
            let mut guard = writer_arc.blocking_lock();
            *guard = None;
        });
        let _ = tokio::time::timeout(Duration::from_millis(500), release_task).await;

        self.mark_eof();
        Ok(self.poll_exit_code())
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        let already_closed = {
            let mut state = lock_unpoison(&self.state);
            if state.closed {
                true
            } else {
                state.closed = true;
                false
            }
        };
        if already_closed {
            return;
        }
        // 先强制结束并尽量回收子进程，再释放 master/writer，杜绝向存活子进程注入 \n\x04 与残留僵尸进程。
        #[cfg(unix)]
        {
            let pid = *lock_unpoison(&self.pid);
            let _ = send_signal_to_process_group(pid, libc::SIGKILL);
        }
        if let Some(mut child) = lock_unpoison(&self.child).take() {
            let _ = child.kill();
            for _ in 0..10 {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        *lock_unpoison(&self.master) = None;
        if let Ok(mut guard) = self.writer.try_lock() {
            *guard = None;
        }
    }
}

/// 校验调用方传入的附加环境变量键值合法性，防止非法键名被错误拼接解释。
fn validate_env_map(env_map: &HashMap<String, String>) -> Result<(), SessionError> {
    for (key, value) in env_map {
        if key.is_empty() || key.contains(['=', '\0']) {
            return Err(SessionError::InvalidInput(format!(
                "非法环境变量名：{key:?}"
            )));
        }
        if value.contains('\0') {
            return Err(SessionError::InvalidInput(format!(
                "环境变量 {key:?} 的值包含非法空字符"
            )));
        }
    }
    Ok(())
}

/// 在 Windows 下去除 `std::fs::canonicalize` 返回的 `\\?\` 逐字前缀，避免破坏子进程工作目录或可执行路径。
#[cfg(windows)]
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path
}

/// 非 Windows 平台无需处理逐字前缀。
#[cfg(not(windows))]
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    path
}

/// 处理 Windows ConPTY 启动时因 `PSEUDOCONSOLE_INHERIT_CURSOR` 发出的首个光标位置查询（`ESC[6n]`）。
/// 仅在流开头逐字节匹配最多 4 字节并回复 `ESC[1;1R]`，避免误把握手字节计入就绪态或干扰应用后续输出；失配、提前 EOF 或回复失败时原样回放已读字节。
#[cfg(any(windows, test))]
fn conpty_startup_prefix(
    reader: &mut impl Read,
    reply: impl FnOnce(&[u8]) -> std::io::Result<()>,
) -> Vec<u8> {
    let mut prefix = Vec::with_capacity(4);
    for &expected in b"\x1b[6n" {
        let mut byte = [0];
        if reader.read_exact(&mut byte).is_err() {
            return prefix;
        }
        prefix.push(byte[0]);
        if byte[0] != expected {
            return prefix;
        }
    }
    if reply(b"\x1b[1;1R").is_ok() {
        prefix.clear();
    }
    prefix
}

/// 按文件系统真实语义校验并解析会话工作目录为绝对路径，避免 `portable-pty` 回退 `$HOME`、二次拼接相对目录或词法折叠破坏符号链接语义。
fn resolve_session_cwd(cwd: Option<&str>) -> Result<PathBuf, SessionError> {
    match cwd {
        Some(dir) => {
            let raw = PathBuf::from(dir);
            let candidate = if raw.is_absolute() {
                raw
            } else {
                std::env::current_dir()
                    .map_err(|err| {
                        SessionError::Io(std::io::Error::new(
                            err.kind(),
                            format!("获取当前工作目录失败：{err}"),
                        ))
                    })?
                    .join(raw)
            };
            match std::fs::metadata(&candidate) {
                Ok(meta) if meta.is_dir() => std::fs::canonicalize(&candidate)
                    .map(strip_verbatim_prefix)
                    .map_err(|err| {
                        SessionError::Io(std::io::Error::new(
                            err.kind(),
                            format!("规范化工作目录失败（{dir}）：{err}"),
                        ))
                    }),
                Ok(_) => Err(SessionError::InvalidInput(format!(
                    "工作目录不是有效目录：{dir}"
                ))),
                Err(err) => Err(SessionError::Io(std::io::Error::new(
                    err.kind(),
                    format!("工作目录不存在或不可访问（{dir}）：{err}"),
                ))),
            }
        }
        None => std::env::current_dir()
            .map(strip_verbatim_prefix)
            .map_err(|err| {
                SessionError::Io(std::io::Error::new(
                    err.kind(),
                    format!("获取当前工作目录失败：{err}"),
                ))
            }),
    }
}

/// 判断可执行文件名是否包含路径分隔符（Unix `/` 或 Windows `/`、`\`、盘符前缀）。
fn has_path_separator(program: &str) -> bool {
    #[cfg(windows)]
    {
        if program.contains(['/', '\\']) {
            return true;
        }
        let bytes = program.as_bytes();
        bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
    }
    #[cfg(not(windows))]
    {
        program.contains('/')
    }
}

/// 将包含路径分隔符的相对可执行程序按目标绝对 `cwd` 直接拼接为绝对路径，保留原始组件（`..`、符号链接、尾斜杠）交由操作系统按真实文件系统语义校验与执行。
fn resolve_command_program(program: &str, effective_cwd: &Path) -> String {
    if !has_path_separator(program) {
        return program.to_owned();
    }
    let path = Path::new(program);
    if path.is_absolute() {
        return program.to_owned();
    }
    effective_cwd.join(path).to_string_lossy().into_owned()
}

/// 缓存本机 `libc::strsignal(sig)` 到信号编号的映射，用于无损还原 Unix 负信号退出码。
#[cfg(unix)]
static UNIX_SIGNAL_NAME_MAP: LazyLock<HashMap<String, i64>> = LazyLock::new(|| {
    let mut map = HashMap::new();
    for sig in 1..=64 {
        // SAFETY: `libc::strsignal` 接受有效信号编号，返回值在非空时指向以 NUL 结尾的静态字符串。
        let ptr = unsafe { libc::strsignal(sig) };
        if !ptr.is_null() {
            // SAFETY: 已检查 `ptr` 非空。
            let name = unsafe { std::ffi::CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned();
            map.entry(name).or_insert(i64::from(sig));
        }
    }
    map
});

/// 将 `portable_pty::ExitStatus` 转换为与 Python `Popen.poll()` 一致的退出码（Unix 信号终止返回负信号编号）。
fn pty_exit_status_to_i64(status: &portable_pty::ExitStatus) -> i64 {
    #[cfg(unix)]
    if let Some(signal_desc) = status.signal() {
        if let Some(&sig) = UNIX_SIGNAL_NAME_MAP.get(signal_desc) {
            return -sig;
        }
        if let Some(rest) = signal_desc.strip_prefix("Signal ")
            && let Ok(sig) = rest.trim().parse::<i64>()
        {
            return -sig;
        }
    }
    i64::from(status.exit_code())
}

/// 在 Unix 平台探测子进程组是否仍有存活成员。
#[cfg(unix)]
fn process_group_exists(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    let Ok(pgid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: 信号 0 仅探测进程组是否存在，不向进程投递实际信号。
    let rc = unsafe { libc::killpg(pgid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// 在 Unix 平台向子进程组发送指定信号；返回 `true` 表示信号成功投递或进程组已不存在。
#[cfg(unix)]
fn send_signal_to_process_group(pid: i64, sig: libc::c_int) -> bool {
    if pid <= 0 {
        return false;
    }
    let Ok(pgid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: pgid 由 portable-pty 通过 setsid() 创建，对应独立的子进程组 leader。
    let rc = unsafe { libc::killpg(pgid, sig) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

type SessionEntries = Arc<Mutex<Vec<(String, Arc<PtySession>)>>>;

/// 管理全部持久 PTY 会话的注册表与生命周期。
#[derive(Clone, Default)]
pub struct SessionManager {
    sessions: SessionEntries,
}

impl SessionManager {
    /// 创建空会话管理器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 创建并启动一个新 PTY 会话，等待就绪后返回状态摘要、初始输出与就绪标记。
    pub async fn open_session(
        &self,
        options: OpenSessionOptions,
    ) -> Result<(SessionInfo, String, bool), SessionError> {
        if let Some(ref pattern) = options.wait_for {
            compile_multiline_regex(pattern, "无效的 wait_for 正则")?;
        }

        let effective_command = options
            .command
            .as_deref()
            .map(str::trim)
            .filter(|cmd| !cmd.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(default_shell_command);

        let session_id = format!("s-{}", random_hex(4));
        let session = Arc::new(PtySession::new(
            session_id.clone(),
            effective_command,
            options.name,
            options.shell,
            options.cols,
            options.rows,
            options.cwd,
            options.env,
            MAX_BUFFER_CHARS,
        ));
        session.start().await?;

        {
            let mut sessions = lock_unpoison(&self.sessions);
            sessions.push((session_id, Arc::clone(&session)));
        }

        let (initial_output, ready) = session
            .wait_ready(
                options.wait_for.as_deref(),
                options.ready_timeout,
                options.settle_ms,
                DEFAULT_MAX_CHARS,
            )
            .await?;
        let info = session.info().await;
        Ok((info, initial_output, ready))
    }

    /// 按 ID 查找会话，不存在时返回清晰中文错误。
    pub async fn get(&self, session_id: &str) -> Result<Arc<PtySession>, SessionError> {
        let sessions = lock_unpoison(&self.sessions);
        sessions
            .iter()
            .find(|(id, _)| id == session_id)
            .map(|(_, session)| Arc::clone(session))
            .ok_or_else(|| SessionError::NotFound(format!("未找到会话：{session_id}")))
    }

    /// 列出当前登记的全部会话状态（严格保持插入顺序）。
    pub async fn list_sessions(&self) -> Vec<SessionInfo> {
        let snapshot: Vec<Arc<PtySession>> = {
            let sessions = lock_unpoison(&self.sessions);
            sessions
                .iter()
                .map(|(_, session)| Arc::clone(session))
                .collect()
        };
        let mut infos = Vec::with_capacity(snapshot.len());
        for session in snapshot {
            infos.push(session.info().await);
        }
        infos
    }

    /// 关闭并移除指定会话。
    pub async fn close_session(&self, session_id: &str) -> Result<Option<i64>, SessionError> {
        let session = {
            let mut sessions = lock_unpoison(&self.sessions);
            let pos = sessions
                .iter()
                .position(|(id, _)| id == session_id)
                .ok_or_else(|| SessionError::NotFound(format!("未找到会话：{session_id}")))?;
            sessions.remove(pos).1
        };
        session.close().await
    }

    /// 并发关闭并清理全部活跃会话，返回成功关闭的数量。
    pub async fn close_all(&self) -> usize {
        let drained = {
            let mut sessions = lock_unpoison(&self.sessions);
            std::mem::take(&mut *sessions)
        };
        if drained.is_empty() {
            return 0;
        }
        let mut join_set = JoinSet::new();
        for (_, session) in drained {
            join_set.spawn(async move { session.close().await });
        }
        let mut closed_count = 0usize;
        while let Some(result) = join_set.join_next().await {
            if matches!(result, Ok(Ok(_))) {
                closed_count += 1;
            }
        }
        closed_count
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn conpty_answers_only_the_initial_cursor_query() {
        let mut input = &b"\x1b[6nPS> \x1b[6n"[..];
        let mut output = Vec::new();
        let prefix = conpty_startup_prefix(&mut input, |bytes| output.write_all(bytes));
        assert!(prefix.is_empty());
        assert_eq!(output, b"\x1b[1;1R");
        assert_eq!(input, b"PS> \x1b[6n");
    }

    #[test]
    fn conpty_preserves_other_prefixes_and_failed_replies() {
        for original in [b"PS> ".as_slice(), b"\x1b[", b"\x1b[?25h", b"\x1b[6"] {
            let mut input = original;
            let mut prefix = conpty_startup_prefix(&mut input, |_| panic!("unexpected reply"));
            prefix.extend_from_slice(input);
            assert_eq!(prefix, original);
        }
        let mut input = &b"\x1b[6n"[..];
        let error = std::io::ErrorKind::BrokenPipe;
        let prefix = conpty_startup_prefix(&mut input, |_| Err(error.into()));
        assert_eq!(prefix, b"\x1b[6n");
    }

    #[test]
    fn test_split_windows_command_line_preserves_backslashes_and_quotes() {
        let ssh_args = split_windows_command_line(
            r#"C:\Windows\System32\OpenSSH\ssh.exe -i C:\Users\demo\.ssh\id_ed25519 user@host"#,
        )
        .expect("Windows 路径拆分失败");
        assert_eq!(
            ssh_args,
            vec![
                r"C:\Windows\System32\OpenSSH\ssh.exe",
                "-i",
                r"C:\Users\demo\.ssh\id_ed25519",
                "user@host",
            ]
        );

        let quoted_args = split_windows_command_line(
            r#""C:\Program Files\PowerShell\7\pwsh.exe" -NoLogo -Command "Write-Host \"hi\"""#,
        )
        .expect("带空格与转义引号参数拆分失败");
        assert_eq!(
            quoted_args,
            vec![
                r"C:\Program Files\PowerShell\7\pwsh.exe",
                "-NoLogo",
                "-Command",
                r#"Write-Host "hi""#,
            ]
        );

        let trailing_slash =
            split_windows_command_line(r#"\\server\share\tool.exe -Dir "C:\My Dir\\" "a""b""#)
                .expect("UNC 与尾随双反斜杠拆分失败");
        assert_eq!(
            trailing_slash,
            vec![r"\\server\share\tool.exe", "-Dir", r"C:\My Dir\", r#"a"b"#]
        );

        assert!(
            split_windows_command_line("   ")
                .expect("空串拆分失败")
                .is_empty()
        );
        assert!(matches!(
            split_windows_command_line(r#""C:\Program Files\pwsh.exe"#),
            Err(SessionError::InvalidInput(_))
        ));
    }

    #[test]
    fn test_incremental_utf8_decoder_preserves_multibyte_boundaries() {
        let mut decoder = IncrementalUtf8Decoder::new();
        let text = "中文测试🚀结束";
        let bytes = text.as_bytes();
        let mut assembled = String::new();
        for byte in bytes {
            assembled.push_str(&decoder.decode(std::slice::from_ref(byte)));
        }
        assembled.push_str(&decoder.finish());
        assert_eq!(assembled, text);
        assert!(!assembled.contains('\u{fffd}'));

        let mut invalid_decoder = IncrementalUtf8Decoder::new();
        assert_eq!(invalid_decoder.decode(&[0xe4, 0xb8]), "");
        assert_eq!(invalid_decoder.decode(b"A"), "\u{fffd}A");
        assert_eq!(invalid_decoder.decode(&[0xe4]), "");
        assert_eq!(invalid_decoder.finish(), "\u{fffd}");
    }

    #[test]
    fn test_session_state_char_trim_and_tail_slicing_utf8_safe() {
        let mut state = SessionState::new(48, 180, 5, utc_now_iso());
        state.append_text("一二三四");
        assert_eq!(state.total_chars(), 4);
        assert_eq!(state.base_offset, 0);
        assert_eq!(state.slice_from(2), "三四");

        state.append_text("五六七");
        assert_eq!(state.total_chars(), 7);
        assert_eq!(state.base_offset, 2);
        assert_eq!(state.buffer_chars, 5);
        assert_eq!(state.buffer, "三四五六七");
        assert_eq!(state.slice_from(0), "三四五六七");
        assert_eq!(state.slice_from(6), "七");
        assert_eq!(state.slice_from(4), "五六七");
        assert_eq!(state.slice_from(7), "");
    }

    #[test]
    fn test_build_run_plan_powershell_single_and_multiline() {
        let single = build_run_plan("Get-Date", "abc123", ShellKind::Powershell);
        assert!(single.preamble.is_empty());
        assert!(!single.final_cmd.contains(&single.start_marker));
        assert!(!single.final_cmd.contains(&single.end_prefix));
        assert!(single.final_cmd.contains("$global:LASTEXITCODE=$null"));
        assert!(single.final_cmd.contains("Get-Date"));
        assert!(single.final_cmd.ends_with('\r'));

        let multi = build_run_plan(
            "Set-Location C:\\Temp\n# comment\nGet-Location",
            "def456",
            ShellKind::Powershell,
        );
        assert!(multi.preamble.is_empty());
        assert!(!multi.final_cmd.contains(&multi.start_marker));
        assert!(!multi.final_cmd.contains(&multi.end_prefix));
        assert!(!multi.final_cmd.contains('\n'));
        assert!(multi.final_cmd.contains("[ScriptBlock]::Create("));
        assert!(multi.final_cmd.ends_with('\r'));
    }

    #[test]
    fn test_build_run_plan_chunks_oversized_commands_with_ack() {
        let big_posix = format!("echo {}", "A".repeat(1200));
        let posix_plan = build_run_plan(&big_posix, "tok001", ShellKind::Posix);
        assert!(posix_plan.preamble.len() >= 3);
        assert!(
            posix_plan
                .preamble
                .iter()
                .all(|(cmd, ack)| cmd.len() < 600 && !cmd.contains(ack))
        );
        assert!(posix_plan.final_cmd.len() < 600);
        assert!(!posix_plan.final_cmd.contains(&posix_plan.start_marker));
        assert!(!posix_plan.final_cmd.contains(&posix_plan.end_prefix));

        let single_plan = build_run_plan(
            &format!("echo A\n{}", "B".repeat(250)),
            "tok003",
            ShellKind::Posix,
        );
        assert!(single_plan.final_cmd.len() < 1000);

        let big_ps = format!("Write-Output '{}'", "B".repeat(1200));
        let ps_plan = build_run_plan(&big_ps, "tok002", ShellKind::Powershell);
        assert!(ps_plan.preamble.len() >= 3);
        assert!(
            ps_plan
                .preamble
                .iter()
                .all(|(cmd, ack)| !cmd.contains('\n') && cmd.len() < 600 && !cmd.contains(ack))
        );
        assert!(!ps_plan.final_cmd.contains('\n'));
        assert!(!ps_plan.final_cmd.contains(&ps_plan.start_marker));
        assert!(!ps_plan.final_cmd.contains(&ps_plan.end_prefix));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_session_manager_list_order_and_invalid_inputs() {
        let manager = SessionManager::new();

        // 非法 wait_for 正则应在拉起子进程前直接拦截，不产生残留会话。
        let bad_regex = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                wait_for: Some("[unclosed".to_owned()),
                ..Default::default()
            })
            .await;
        assert!(matches!(bad_regex, Err(SessionError::InvalidInput(_))));
        assert!(manager.list_sessions().await.is_empty());

        // 空引号命令应返回 InvalidInput。
        let empty_cmd = manager
            .open_session(OpenSessionOptions {
                command: Some("''".to_owned()),
                ..Default::default()
            })
            .await;
        assert!(matches!(empty_cmd, Err(SessionError::InvalidInput(_))));

        // 验证 list_sessions 保持插入顺序，且关闭中间会话后剩余顺序不变。
        let (info_1, _, _) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                name: Some("first".to_owned()),
                settle_ms: 80,
                ..Default::default()
            })
            .await
            .expect("打开会话 1 失败");
        let (info_2, _, _) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                name: Some("second".to_owned()),
                settle_ms: 80,
                ..Default::default()
            })
            .await
            .expect("打开会话 2 失败");
        let (info_3, _, _) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                name: Some("third".to_owned()),
                settle_ms: 80,
                ..Default::default()
            })
            .await
            .expect("打开会话 3 失败");

        let names_before: Vec<Option<String>> = manager
            .list_sessions()
            .await
            .into_iter()
            .map(|item| item.name)
            .collect();
        assert_eq!(
            names_before,
            vec![
                Some("first".to_owned()),
                Some("second".to_owned()),
                Some("third".to_owned()),
            ]
        );

        manager
            .close_session(&info_2.session_id)
            .await
            .expect("关闭会话 2 失败");
        let ids_after: Vec<String> = manager
            .list_sessions()
            .await
            .into_iter()
            .map(|item| item.session_id)
            .collect();
        assert_eq!(ids_after, vec![info_1.session_id, info_3.session_id]);

        assert_eq!(manager.close_all().await, 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_pty_session_run_lifecycle_and_state_persistence() {
        let manager = SessionManager::new();
        let (info, _initial, ready) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                name: Some("sh-test".to_owned()),
                ready_timeout: 3.0,
                settle_ms: 150,
                ..Default::default()
            })
            .await
            .expect("打开 /bin/sh 会话失败");
        assert!(info.alive);
        assert!(ready);

        let session = manager.get(&info.session_id).await.expect("查找会话失败");

        // 确认分配了真实控制终端，且首字符未丢失。
        let tty_res = session
            .run("tty", RunOptions::default())
            .await
            .expect("执行 tty 失败");
        assert_eq!(tty_res.exit_code, Some(0));
        assert!(!tty_res.timed_out);
        assert!(tty_res.output.contains("/dev/"));

        // 验证失败命令可立刻拿回真实退出码。
        let fail_res = session
            .run("(exit 42)", RunOptions::default())
            .await
            .expect("执行 exit 42 失败");
        assert_eq!(fail_res.exit_code, Some(42));
        assert!(!fail_res.timed_out);

        // 验证无尾换行的输出与去回显效果。
        let no_nl = session
            .run("printf 'exact-value'", RunOptions::default())
            .await
            .expect("执行 printf 失败");
        assert_eq!(no_nl.exit_code, Some(0));
        assert_eq!(no_nl.output, "exact-value");

        // 验证持久工作目录与环境变量在后续 run 中保持生效。
        let env_res = session
            .run(
                "cd /tmp && export GTMCP_VAR=hello_world",
                RunOptions::default(),
            )
            .await
            .expect("设置环境变量失败");
        assert_eq!(env_res.exit_code, Some(0));

        let check_res = session
            .run(
                r#"printf "%s|%s" "$(pwd -P)" "$GTMCP_VAR""#,
                RunOptions::default(),
            )
            .await
            .expect("检查目录与环境变量失败");
        assert_eq!(check_res.exit_code, Some(0));
        assert!(check_res.output.ends_with("/tmp|hello_world"));

        // 验证多行脚本和注释兼容性。
        let multiline_res = session
            .run(
                "x=10 # 行尾注释\ny=20\nprintf '%d' $((x + y))",
                RunOptions::default(),
            )
            .await
            .expect("执行多行脚本失败");
        assert_eq!(multiline_res.exit_code, Some(0));
        assert_eq!(multiline_res.output, "30");

        manager.close_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_pty_progress_bar_folding_and_utf8_boundary() {
        let manager = SessionManager::new();
        let (info, _, _) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("打开 /bin/sh 会话失败");
        let session = manager.get(&info.session_id).await.expect("查找会话失败");

        let progress_res = session
            .run(
                r#"python3 -c "import sys; [sys.stdout.write(f'进度 [{i}/200]\r') for i in range(1, 201)]; sys.stdout.write('进度 [200/200]\n')""#,
                RunOptions::default(),
            )
            .await
            .expect("执行进度条命令失败");
        assert_eq!(progress_res.exit_code, Some(0));
        assert_eq!(progress_res.output, "进度 [200/200]\n");

        // 输出超过 18KB 的三字节中文字符，验证跨缓冲区边界不会产生替换乱码字符。
        let utf8_res = session
            .run(
                r#"python3 -c "print('中文测试字符' * 1000)""#,
                RunOptions::default(),
            )
            .await
            .expect("执行中文大输出失败");
        assert_eq!(utf8_res.exit_code, Some(0));
        assert!(!utf8_res.output.contains('\u{fffd}'));
        assert_eq!(
            utf8_res.output,
            format!("{}\n", "中文测试字符".repeat(1000))
        );

        manager.close_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_interact_does_not_skip_already_buffered_fast_output() {
        let manager = SessionManager::new();
        let (info, _, _) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("打开 /bin/sh 会话失败");
        let session = manager.get(&info.session_id).await.expect("查找会话失败");

        // 发完立即返回（settle_ms=0），不推进读指针跳过后续响应。
        let send_res = session
            .interact(InteractOptions {
                input_text: "echo FAST_BUFFERED_OK".to_owned(),
                append_newline: true,
                settle_ms: 0,
                ..Default::default()
            })
            .await
            .expect("发送交互输入失败");
        assert_eq!(send_res.output, "");

        // 故意等待让快命令早早跑完，全部输出落在缓冲区中。
        tokio::time::sleep(Duration::from_millis(150)).await;

        let started = Instant::now();
        let wait_res = session
            .interact(InteractOptions {
                wait_for: Some("FAST_BUFFERED_OK".to_owned()),
                timeout: 3.0,
                ..Default::default()
            })
            .await
            .expect("等待快命令输出失败");
        let elapsed = started.elapsed();
        assert!(wait_res.matched);
        assert!(!wait_res.timed_out);
        assert_eq!(wait_res.match_text.as_deref(), Some("FAST_BUFFERED_OK"));
        assert!(elapsed < Duration::from_millis(500));

        manager.close_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_timeout_ctrl_c_recovery_and_interactive_prompt() {
        let manager = SessionManager::new();
        let (info, _, _) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("打开 /bin/sh 会话失败");
        let session = manager.get(&info.session_id).await.expect("查找会话失败");

        let timeout_res = session
            .run(
                "echo BEFORE_SLEEP; sleep 10",
                RunOptions {
                    timeout: 0.4,
                    ..Default::default()
                },
            )
            .await
            .expect("超时命令执行失败");
        assert!(timeout_res.timed_out);
        assert_eq!(timeout_res.exit_code, None);
        assert!(timeout_res.output.contains("BEFORE_SLEEP"));

        // 发送 control_char="c"（Ctrl-C）中断阻塞命令并验证会话可继续结构化执行。
        session
            .interact(InteractOptions {
                control_char: Some(ControlChar::C),
                settle_ms: 150,
                timeout: 2.0,
                ..Default::default()
            })
            .await
            .expect("发送 Ctrl-C 失败");
        let recover_res = session
            .run("echo RECOVERED", RunOptions::default())
            .await
            .expect("恢复执行失败");
        assert_eq!(recover_res.exit_code, Some(0));
        assert_eq!(recover_res.output, "RECOVERED\n");

        let invalid_err = session
            .interact(InteractOptions {
                input_text: "abc".to_owned(),
                control_char: Some(ControlChar::C),
                ..Default::default()
            })
            .await
            .expect_err("互斥参数未报错");
        assert!(matches!(invalid_err, SessionError::InvalidInput(_)));
        assert!(invalid_err.to_string().contains("control_char 不能与"));

        // 交互式问答流程。
        let prompt_res = session
            .interact(InteractOptions {
                input_text: r#"python3 -c 'val = input("TOKEN? "); print("GOT:" + val)'"#
                    .to_owned(),
                append_newline: true,
                wait_for: Some(r"TOKEN\?".to_owned()),
                timeout: 5.0,
                ..Default::default()
            })
            .await
            .expect("启动交互问答失败");
        assert!(prompt_res.matched);

        let answer_res = session
            .interact(InteractOptions {
                input_text: "secret-99".to_owned(),
                append_newline: true,
                wait_for: Some("GOT:secret-99".to_owned()),
                timeout: 5.0,
                ..Default::default()
            })
            .await
            .expect("回复交互问答失败");
        assert!(answer_res.matched);
        assert!(answer_res.output.contains("GOT:secret-99"));

        manager.close_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_close_terminates_process_and_missing_session_raises() {
        let manager = SessionManager::new();
        let (info, _, _) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("打开 /bin/sh 会话失败");
        let session = manager.get(&info.session_id).await.expect("查找会话失败");
        assert!(session.alive().await);

        manager
            .close_session(&info.session_id)
            .await
            .expect("关闭会话失败");
        assert!(!session.alive().await);
        assert!(manager.list_sessions().await.is_empty());

        let missing = manager.get(&info.session_id).await;
        assert!(matches!(missing, Err(SessionError::NotFound(_))));
        if let Err(err) = missing {
            assert!(err.to_string().contains("未找到会话"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_pty_session_works_with_interactive_zsh() {
        if !std::path::Path::new("/bin/zsh").exists() {
            return;
        }
        let manager = SessionManager::new();
        let (info, _, ready) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/zsh -f".to_owned()),
                ready_timeout: 3.0,
                settle_ms: 150,
                ..Default::default()
            })
            .await
            .expect("打开 /bin/zsh 会话失败");
        assert!(info.alive);
        assert!(ready);

        let session = manager.get(&info.session_id).await.expect("查找会话失败");
        let res = session
            .run("echo ZSH_OK && false", RunOptions::default())
            .await
            .expect("执行 zsh 命令失败");
        assert_eq!(res.exit_code, Some(1));
        assert_eq!(res.output, "ZSH_OK\n");

        // 验证含 Tab 缩进的 heredoc 与带 # 的内容不会触发 zle 补全或注释截断。
        let heredoc_res = session
            .run(
                "cat <<'EOF'\n\tcol1\t#note\n\tcol2\nEOF",
                RunOptions::default(),
            )
            .await
            .expect("执行 heredoc 失败");
        assert_eq!(heredoc_res.exit_code, Some(0));
        assert_eq!(heredoc_res.output, "\tcol1\t#note\n\tcol2\n");

        // 验证较长多行脚本（编码后 >1KB）在交互式 zsh 下可无损执行且不触发 PS2 丢字节。
        let suffix = "x".repeat(20);
        let long_lines = (0..25)
            .map(|i| format!("echo LINE_{i:02}_{suffix}"))
            .collect::<Vec<_>>()
            .join("\n");
        let long_res = session
            .run(&long_lines, RunOptions::default())
            .await
            .expect("执行长脚本失败");
        assert_eq!(long_res.exit_code, Some(0));
        assert!(long_res.output.starts_with("LINE_00_"));
        assert!(long_res.output.ends_with(&format!("LINE_24_{suffix}\n")));

        // 验证多行语法错误会立即返回非 0 退出码且不卡死会话。
        let err_res = session
            .run("echo 'unclosed\nsecond_line", RunOptions::default())
            .await
            .expect("执行语法错误脚本失败");
        assert!(err_res.exit_code.is_some());
        assert_ne!(err_res.exit_code, Some(0));

        let after_err = session
            .run("echo STILL_ALIVE", RunOptions::default())
            .await
            .expect("语法错误后继续执行失败");
        assert_eq!(after_err.exit_code, Some(0));
        assert_eq!(after_err.output, "STILL_ALIVE\n");

        manager.close_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_session_run_incremental_scan_avoids_repeated_full_clean() {
        let manager = SessionManager::new();
        let (info, _, _) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("打开 /bin/sh 会话失败");
        let session = manager.get(&info.session_id).await.expect("查找会话失败");

        let large_clean_calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&large_clean_calls);
        session.set_clean_hook(Arc::new(
            move |text, strip_ansi, fold_cr, initial_row, rows, cols| {
                if text.len() > 10_000 {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                clean_terminal_output(text, strip_ansi, fold_cr, initial_row, rows, cols)
            },
        ));

        let res = session
            .run(
                r#"python3 -c "import sys; [sys.stdout.write(f'row-{i:05d}-' + 'a'*100 + '\n') for i in range(2500)]""#,
                RunOptions {
                    max_chars: 0,
                    ..Default::default()
                },
            )
            .await
            .expect("执行大输出命令失败");
        assert_eq!(res.exit_code, Some(0));
        assert!(!res.timed_out);
        assert!(res.output.contains("row-00000-"));
        assert!(res.output.contains("row-02499-"));
        assert!(large_clean_calls.load(Ordering::SeqCst) <= 2);

        manager.close_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_interact_settle_mode_reports_timeout_when_silent_or_streaming() {
        let manager = SessionManager::new();
        let (info, _, _) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("打开 /bin/sh 会话失败");
        let session = manager.get(&info.session_id).await.expect("查找会话失败");

        let silent_res = session
            .interact(InteractOptions {
                timeout: 0.25,
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("静默超时等待失败");
        assert!(silent_res.timed_out);
        assert_eq!(silent_res.output, "");

        let stream_res = session
            .interact(InteractOptions {
                input_text: "i=0; while [ $i -lt 40 ]; do echo $i; sleep 0.05; i=$((i+1)); done"
                    .to_owned(),
                append_newline: true,
                timeout: 0.6,
                settle_ms: 150,
                ..Default::default()
            })
            .await
            .expect("持续刷屏等待失败");
        assert!(stream_res.timed_out);
        assert!(stream_res.output.contains('0'));

        session
            .interact(InteractOptions {
                control_char: Some(ControlChar::C),
                settle_ms: 100,
                timeout: 2.0,
                ..Default::default()
            })
            .await
            .expect("中断刷屏进程失败");

        manager.close_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_pty_session_large_single_and_multiline_via_ack_chunking() {
        let manager = SessionManager::new();
        let (info, _, _) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("打开 /bin/sh 会话失败");
        let session = manager.get(&info.session_id).await.expect("查找会话失败");

        let expected_z = "Z".repeat(1600);
        let single_res = session
            .run(
                &format!("printf '%s' {expected_z}"),
                RunOptions {
                    timeout: 5.0,
                    ..Default::default()
                },
            )
            .await
            .expect("超长单行执行失败");
        assert_eq!(single_res.exit_code, Some(0));
        assert_eq!(single_res.output, expected_z);

        let suffix = "y".repeat(40);
        let big_script = (0..80)
            .map(|i| format!("echo CHUNK_{i:03}_{suffix}"))
            .collect::<Vec<_>>()
            .join("\n");
        let multi_res = session
            .run(
                &big_script,
                RunOptions {
                    timeout: 10.0,
                    ..Default::default()
                },
            )
            .await
            .expect("大脚本分片执行失败");
        assert_eq!(multi_res.exit_code, Some(0));
        assert!(multi_res.output.starts_with("CHUNK_000_"));
        assert!(multi_res.output.ends_with(&format!("CHUNK_079_{suffix}\n")));

        manager.close_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_close_idle_posix_session_exits_gracefully_with_zero() {
        let manager = SessionManager::new();
        let (info, _, _) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("打开 /bin/sh 会话失败");
        let exit_code = manager
            .close_session(&info.session_id)
            .await
            .expect("关闭会话失败");
        assert_eq!(exit_code, Some(0));

        manager.close_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_posix_run_reports_failure_when_base64_missing() {
        let manager = SessionManager::new();
        let (info, _, _) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("打开 /bin/sh 会话失败");
        let session = manager.get(&info.session_id).await.expect("查找会话失败");

        let hide = session
            .run(
                "__gtm_old_path=$PATH; PATH=/nonexistent",
                RunOptions::default(),
            )
            .await
            .expect("清空 PATH 失败");
        assert_eq!(hide.exit_code, Some(0));

        let multi_res = session
            .run(
                "echo A\necho B",
                RunOptions {
                    timeout: 5.0,
                    ..Default::default()
                },
            )
            .await
            .expect("缺 base64 多行执行失败");
        assert_eq!(multi_res.exit_code, Some(127));
        assert!(multi_res.output.contains("base64 decode failed"));

        let suffix = "z".repeat(30);
        let big_script = (0..40)
            .map(|i| format!("echo LINE_{i:03}_{suffix}"))
            .collect::<Vec<_>>()
            .join("\n");
        let chunked_res = session
            .run(
                &big_script,
                RunOptions {
                    timeout: 10.0,
                    ..Default::default()
                },
            )
            .await
            .expect("缺 base64 分片执行失败");
        assert_eq!(chunked_res.exit_code, Some(127));
        assert!(chunked_res.output.contains("base64 decode failed"));
        assert!(!chunked_res.output.contains("LINE_000_"));

        let restore = session
            .run(
                r#"PATH=$__gtm_old_path; echo "$PATH""#,
                RunOptions::default(),
            )
            .await
            .expect("恢复 PATH 失败");
        assert_eq!(restore.exit_code, Some(0));

        let ok_res = session
            .run(
                "echo A\necho B",
                RunOptions {
                    timeout: 5.0,
                    ..Default::default()
                },
            )
            .await
            .expect("恢复 PATH 后执行失败");
        assert_eq!(ok_res.exit_code, Some(0));
        assert_eq!(ok_res.output, "A\nB\n");

        manager.close_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_close_all_continues_when_single_session_close_fails() {
        let manager = SessionManager::new();
        let (info_a, _, _) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("打开会话 A 失败");
        let (info_b, _, _) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("打开会话 B 失败");

        let broken = manager
            .get(&info_a.session_id)
            .await
            .expect("获取会话 A 失败");
        let healthy = manager
            .get(&info_b.session_id)
            .await
            .expect("获取会话 B 失败");
        broken.set_fail_next_close(true);

        let closed = manager.close_all().await;
        // 无论断言是否通过都清理掉刻意失败的会话 A，避免泄漏子进程。
        let _ = broken.close().await;

        assert_eq!(closed, 1);
        assert!(!healthy.alive().await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_powershell_session_disables_psreadline_handles_conpty_and_exits_zero() {
        let tmp_dir = tempfile::tempdir().expect("创建临时目录失败");
        let fake_ps = tmp_dir.path().join("fake_pwsh.py");
        let log_file = tmp_dir.path().join("received.log");

        let fake_ps_script = r#"import pathlib, re, sys

log_path = pathlib.Path(sys.argv[1])
sys.stdout.write("\x1b[12;1HPowerShell 7.6.10\r\nPS> ")
sys.stdout.flush()

for raw_line in sys.stdin:
    line = raw_line.strip()
    with log_path.open("a", encoding="utf-8") as fh:
        fh.write(line + "\n")
    if line == "exit":
        sys.exit(0)
    if "Set-PSReadLineOption" in line:
        sys.stdout.write("\x1b[13;1HPS> ")
        sys.stdout.flush()
        continue
    m = re.search(r"'__GTMCP_S_'\+'([0-9a-f]+)'\+'__'", line)
    if m is None:
        continue
    tok = m.group(1)
    if "BLANK_LINES" in line:
        # 模拟 ConPTY：光标在第 13 行输出 a 后，用 CUP 跳到第 16 行输出 b。
        sys.stdout.write(
            f"\x1b[13;1H__GTMCP_S_{tok}__\r\n"
            f"a\x1b[16;1Hb\x1b[17;1H__GTMCP_E_{tok}__:0__\r\nPS> "
        )
    elif "STUCK_END" in line:
        # 模拟哨兵紧贴正文行尾未换行的极端粘行情况。
        sys.stdout.write(
            f"__GTMCP_S_{tok}__Name  Value\r\nWSMan  WSMan__GTMCP_E_{tok}__:0__\r\nPS> "
        )
    else:
        sys.stdout.write(
            f"\r\n__GTMCP_S_{tok}__\r\nOK\r\n__GTMCP_E_{tok}__:0__\r\nPS> "
        )
    sys.stdout.flush()
"#;
        std::fs::write(&fake_ps, fake_ps_script).expect("写入模拟 PowerShell 脚本失败");

        let python_bin = which::which("python3")
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "python3".to_owned());
        let cmd = format!(
            "{} -u {} {}",
            shell_words::quote(&python_bin),
            shell_words::quote(&fake_ps.to_string_lossy()),
            shell_words::quote(&log_file.to_string_lossy()),
        );

        let manager = SessionManager::new();
        let (info, _, ready) = manager
            .open_session(OpenSessionOptions {
                command: Some(cmd),
                shell: ShellKind::Powershell,
                ready_timeout: 3.0,
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("打开模拟 PowerShell 会话失败");
        assert!(info.alive);
        assert!(ready);
        assert_eq!(info.startup_warning, None);

        let session = manager.get(&info.session_id).await.expect("查找会话失败");
        let blank_res = session
            .run(
                "BLANK_LINES",
                RunOptions {
                    timeout: 5.0,
                    ..Default::default()
                },
            )
            .await
            .expect("执行 BLANK_LINES 失败");
        assert_eq!(blank_res.exit_code, Some(0));
        assert!(!blank_res.timed_out);
        assert_eq!(blank_res.output, "a\n\nb");

        let stuck_res = session
            .run(
                "STUCK_END",
                RunOptions {
                    timeout: 5.0,
                    ..Default::default()
                },
            )
            .await
            .expect("执行 STUCK_END 失败");
        assert_eq!(stuck_res.exit_code, Some(0));
        assert!(!stuck_res.timed_out);
        assert_eq!(stuck_res.output, "Name  Value\nWSMan  WSMan");

        let exit_code = manager
            .close_session(&info.session_id)
            .await
            .expect("关闭模拟 PowerShell 会话失败");
        assert_eq!(exit_code, Some(0));
        manager.close_all().await;

        let received_text = std::fs::read_to_string(&log_file).expect("读取接收日志失败");
        let received: Vec<&str> = received_text.lines().collect();
        let init_lines: Vec<&&str> = received
            .iter()
            .filter(|line| line.contains("Set-PSReadLineOption"))
            .collect();
        assert_eq!(init_lines.len(), 1);
        assert!(init_lines[0].contains("HistorySaveStyle SaveNothing"));
        assert!(init_lines[0].contains("PredictionSource None"));
        assert_eq!(received.last().copied(), Some("exit"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_unready_hanging_and_early_exit_sessions_warn_and_guard_run() {
        let manager = SessionManager::new();

        let (hang_info, hang_out, hang_ready) = manager
            .open_session(OpenSessionOptions {
                command: Some("sleep 10".to_owned()),
                ready_timeout: 0.25,
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("打开挂起会话失败");
        assert!(hang_info.alive);
        assert!(!hang_ready);
        assert!(!hang_info.ready);
        assert_eq!(hang_out, "");
        assert!(
            hang_info
                .startup_warning
                .as_deref()
                .is_some_and(|w| w.contains("未收到任何输出"))
        );

        let hang_session = manager
            .get(&hang_info.session_id)
            .await
            .expect("查找挂起会话失败");
        let hang_err = hang_session
            .run(
                "echo should_block",
                RunOptions {
                    timeout: 1.0,
                    ..Default::default()
                },
            )
            .await
            .expect_err("挂起会话未拦截 run");
        assert!(hang_err.to_string().contains("尚未就绪"));

        let (dead_info, dead_out, dead_ready) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh -c 'echo Connection closed; exit 255'".to_owned()),
                ready_timeout: 2.0,
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("打开提前退出会话失败");
        assert!(!dead_info.alive);
        assert!(!dead_ready);
        assert!(!dead_info.ready);
        assert_eq!(dead_info.exit_code, Some(255));
        assert!(dead_out.contains("Connection closed"));
        assert!(
            dead_info
                .startup_warning
                .as_deref()
                .is_some_and(|w| w.contains("提前退出"))
        );

        let dead_session = manager
            .get(&dead_info.session_id)
            .await
            .expect("查找提前退出会话失败");
        let dead_err = dead_session
            .run(
                "echo dead",
                RunOptions {
                    timeout: 1.0,
                    ..Default::default()
                },
            )
            .await
            .expect_err("已结束会话未拦截 run");
        assert!(dead_err.to_string().contains("已结束"));

        // wait_for 未命中导致 ready=false 时，传 force=true 可执行并自动恢复就绪态。
        let (unmatched_info, _, unmatched_ready) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                wait_for: Some("NEVER_MATCH_PROMPT".to_owned()),
                ready_timeout: 0.2,
                settle_ms: 50,
                ..Default::default()
            })
            .await
            .expect("打开 wait_for 未命中会话失败");
        assert!(unmatched_info.alive);
        assert!(!unmatched_ready);
        assert!(unmatched_info.startup_warning.is_some());

        let unmatched_session = manager
            .get(&unmatched_info.session_id)
            .await
            .expect("查找 wait_for 未命中会话失败");
        let blocked_err = unmatched_session
            .run(
                "echo blocked",
                RunOptions {
                    timeout: 1.0,
                    ..Default::default()
                },
            )
            .await
            .expect_err("wait_for 未命中会话未拦截 run");
        assert!(blocked_err.to_string().contains("尚未就绪"));

        let forced_res = unmatched_session
            .run(
                "echo FORCED_OK",
                RunOptions {
                    timeout: 3.0,
                    force: true,
                    ..Default::default()
                },
            )
            .await
            .expect("force 执行失败");
        assert_eq!(forced_res.exit_code, Some(0));
        assert_eq!(forced_res.output, "FORCED_OK\n");
        assert!(unmatched_session.ready().await);

        let follow_up = unmatched_session
            .run(
                "echo AFTER_FORCE",
                RunOptions {
                    timeout: 3.0,
                    ..Default::default()
                },
            )
            .await
            .expect("恢复就绪后续执行失败");
        assert_eq!(follow_up.exit_code, Some(0));
        assert_eq!(follow_up.output, "AFTER_FORCE\n");

        manager.close_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_open_session_cwd_and_env_semantics() {
        let manager = SessionManager::new();

        // cwd=None 应继承当前进程工作目录，而非被 portable-pty 强切至 $HOME。
        let expected_cur_dir =
            std::fs::canonicalize(std::env::current_dir().expect("获取当前工作目录失败"))
                .expect("规范化当前工作目录失败");
        let (default_info, _, default_ready) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("缺省 cwd 打开会话失败");
        assert!(default_ready);
        let default_session = manager
            .get(&default_info.session_id)
            .await
            .expect("获取默认会话失败");
        let default_pwd = default_session
            .run("pwd -P", RunOptions::default())
            .await
            .expect("获取默认 pwd 失败");
        assert_eq!(default_pwd.exit_code, Some(0));
        assert_eq!(PathBuf::from(default_pwd.output.trim()), expected_cur_dir);

        // 指定有效目录与自定义环境变量应精确生效，同时保留默认 TERM/PAGER/GIT_PAGER。
        let tmp_dir = tempfile::tempdir().expect("创建临时目录失败");
        let expected_tmp = std::fs::canonicalize(tmp_dir.path()).expect("规范化临时目录失败");
        let mut custom_env = HashMap::new();
        custom_env.insert("GTMCP_CUSTOM_ENV".to_owned(), "rust_ok".to_owned());
        let (custom_info, _, custom_ready) = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                cwd: Some(tmp_dir.path().to_string_lossy().into_owned()),
                env: Some(custom_env),
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("指定 cwd/env 打开会话失败");
        assert!(custom_ready);
        let custom_session = manager
            .get(&custom_info.session_id)
            .await
            .expect("获取自定义会话失败");
        let custom_check = custom_session
            .run(
                r#"printf "%s|%s|%s|%s" "$(pwd -P)" "$GTMCP_CUSTOM_ENV" "$PAGER" "$GIT_PAGER""#,
                RunOptions::default(),
            )
            .await
            .expect("校验 cwd 与 env 失败");
        assert_eq!(custom_check.exit_code, Some(0));
        let expected_pager = std::env::var("PAGER").unwrap_or_else(|_| "cat".to_owned());
        let expected_git_pager = std::env::var("GIT_PAGER").unwrap_or_else(|_| "cat".to_owned());
        assert_eq!(
            custom_check.output,
            format!(
                "{}|rust_ok|{}|{}",
                expected_tmp.display(),
                expected_pager,
                expected_git_pager
            )
        );

        // 指定不存在目录应立即报错且绝不静默回退 $HOME，同时不遗留会话。
        let missing_dir = tmp_dir.path().join("nonexistent_dir_xyz");
        let missing_err = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                cwd: Some(missing_dir.to_string_lossy().into_owned()),
                ..Default::default()
            })
            .await
            .expect_err("不存在的 cwd 未报错");
        assert!(matches!(missing_err, SessionError::Io(_)));
        assert!(missing_err.to_string().contains("工作目录不存在或不可访问"));

        // 指定普通文件作为 cwd 应返回 InvalidInput。
        let plain_file = tmp_dir.path().join("not_a_dir.txt");
        std::fs::write(&plain_file, "hello").expect("创建测试文件失败");
        let file_cwd_err = manager
            .open_session(OpenSessionOptions {
                command: Some("/bin/sh".to_owned()),
                cwd: Some(plain_file.to_string_lossy().into_owned()),
                ..Default::default()
            })
            .await
            .expect_err("文件路径作为 cwd 未报错");
        assert!(matches!(file_cwd_err, SessionError::InvalidInput(_)));
        assert!(file_cwd_err.to_string().contains("不是有效目录"));

        assert_eq!(manager.list_sessions().await.len(), 2);
        manager.close_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_close_unready_hanging_session_writes_nothing_to_child() {
        let tmp_dir = tempfile::tempdir().expect("创建临时目录失败");
        let probe_script = tmp_dir.path().join("hang_probe.py");
        let rx_log = tmp_dir.path().join("stdin_received.bin");

        let script = r#"import os, select, signal, sys

log_path = sys.argv[1]
signal.signal(signal.SIGTERM, signal.SIG_IGN)
fd = sys.stdin.fileno()

while True:
    ready, _, _ = select.select([fd], [], [], 0.05)
    if ready:
        data = os.read(fd, 1024)
        if not data:
            break
        with open(log_path, "ab") as fh:
            fh.write(data)
            fh.flush()
"#;
        std::fs::write(&probe_script, script).expect("写入挂起探测脚本失败");

        let python_bin = which::which("python3")
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "python3".to_owned());
        let cmd = format!(
            "{} -u {} {}",
            shell_words::quote(&python_bin),
            shell_words::quote(&probe_script.to_string_lossy()),
            shell_words::quote(&rx_log.to_string_lossy()),
        );

        let manager = SessionManager::new();
        let (info, initial_out, ready) = manager
            .open_session(OpenSessionOptions {
                command: Some(cmd),
                ready_timeout: 0.25,
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("打开挂起探测会话失败");
        assert!(info.alive);
        assert!(!ready);
        assert_eq!(initial_out, "");

        let session = manager
            .get(&info.session_id)
            .await
            .expect("获取挂起探测会话失败");
        manager
            .close_session(&info.session_id)
            .await
            .expect("关闭挂起探测会话失败");
        assert!(!session.alive().await);

        let received_bytes = std::fs::read(&rx_log).unwrap_or_default();
        assert!(
            received_bytes.is_empty(),
            "未就绪挂起会话关闭期间不应向子进程注入任何字节，实际收到：{received_bytes:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_powershell_session_handles_u32_ntstatus_exit_code() {
        let tmp_dir = tempfile::tempdir().expect("创建临时目录失败");
        let fake_ps = tmp_dir.path().join("fake_pwsh_ntstatus.py");

        let script = r#"import re, sys

sys.stdout.write("PS> ")
sys.stdout.flush()

for raw_line in sys.stdin:
    line = raw_line.strip()
    if line == "exit":
        sys.exit(0)
    if "Set-PSReadLineOption" in line:
        sys.stdout.write("PS> ")
        sys.stdout.flush()
        continue
    m = re.search(r"'__GTMCP_S_'\+'([0-9a-f]+)'\+'__'", line)
    if m is None:
        continue
    tok = m.group(1)
    if "NTSTATUS" in line:
        sys.stdout.write(f"__GTMCP_S_{tok}__\r\nCRASHED\r\n__GTMCP_E_{tok}__:3221225786__\r\nPS> ")
    elif "NEG_EXIT" in line:
        sys.stdout.write(f"__GTMCP_S_{tok}__\r\nNEG\r\n__GTMCP_E_{tok}__:-1__\r\nPS> ")
    else:
        sys.stdout.write(f"__GTMCP_S_{tok}__\r\nOK\r\n__GTMCP_E_{tok}__:0__\r\nPS> ")
    sys.stdout.flush()
"#;
        std::fs::write(&fake_ps, script).expect("写入 NTSTATUS 模拟脚本失败");

        let python_bin = which::which("python3")
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "python3".to_owned());
        let cmd = format!(
            "{} -u {}",
            shell_words::quote(&python_bin),
            shell_words::quote(&fake_ps.to_string_lossy()),
        );

        let manager = SessionManager::new();
        let (info, _, ready) = manager
            .open_session(OpenSessionOptions {
                command: Some(cmd),
                shell: ShellKind::Powershell,
                ready_timeout: 3.0,
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("打开 NTSTATUS 模拟 PowerShell 会话失败");
        assert!(ready);

        let session = manager
            .get(&info.session_id)
            .await
            .expect("获取 NTSTATUS 会话失败");
        let ntstatus_res = session
            .run(
                "NTSTATUS",
                RunOptions {
                    timeout: 3.0,
                    ..Default::default()
                },
            )
            .await
            .expect("执行 NTSTATUS 失败");
        assert!(!ntstatus_res.timed_out);
        assert_eq!(ntstatus_res.exit_code, Some(3_221_225_786));
        assert_eq!(ntstatus_res.output, "CRASHED");

        let neg_res = session
            .run(
                "NEG_EXIT",
                RunOptions {
                    timeout: 3.0,
                    ..Default::default()
                },
            )
            .await
            .expect("执行负退出码失败");
        assert!(!neg_res.timed_out);
        assert_eq!(neg_res.exit_code, Some(-1));
        assert_eq!(neg_res.output, "NEG");

        let exit_code = manager
            .close_session(&info.session_id)
            .await
            .expect("关闭 NTSTATUS 会话失败");
        assert_eq!(exit_code, Some(0));
    }

    #[test]
    fn test_snapshot_cursor_advancement_preserves_concurrent_appends() {
        let mut state = SessionState::new(48, 180, 1024, utc_now_iso());
        state.append_text("first-chunk\n");
        let snap = state.snapshot_from(0);
        assert_eq!(snap.text, "first-chunk\n");
        assert_eq!(snap.end_offset, 12);
        assert!(!snap.buffer_truncated);

        // 模拟清洗快照期间后台读取线程并发追加新输出。
        state.append_text("second-chunk\n");
        state.advance_read_cursor_to(snap.end_offset, snap.end_cursor_row);
        assert_eq!(state.read_cursor, 12);

        let next_snap = state.snapshot_from(state.read_cursor);
        assert_eq!(next_snap.text, "second-chunk\n");
        assert_eq!(next_snap.end_offset, 25);
        assert!(!next_snap.buffer_truncated);
    }

    #[test]
    fn test_default_shell_matches_platform_default_command() {
        let opts = OpenSessionOptions::default();
        assert_eq!(opts.shell, ShellKind::platform_default());
        #[cfg(windows)]
        {
            assert_eq!(opts.shell, ShellKind::Powershell);
            assert_eq!(default_shell_command(), "powershell.exe");
        }
        #[cfg(not(windows))]
        {
            assert_eq!(opts.shell, ShellKind::Posix);
        }
    }

    #[test]
    fn test_invalid_env_keys_and_values_are_rejected() {
        let mut bad_eq = HashMap::new();
        bad_eq.insert("GTMCP_DEMO=extra".to_owned(), "VALUE".to_owned());
        assert!(matches!(
            validate_env_map(&bad_eq),
            Err(SessionError::InvalidInput(_))
        ));

        let mut empty_key = HashMap::new();
        empty_key.insert(String::new(), "VALUE".to_owned());
        assert!(matches!(
            validate_env_map(&empty_key),
            Err(SessionError::InvalidInput(_))
        ));

        let mut nul_val = HashMap::new();
        nul_val.insert("OK_KEY".to_owned(), "a\0b".to_owned());
        assert!(matches!(
            validate_env_map(&nul_val),
            Err(SessionError::InvalidInput(_))
        ));

        let mut valid = HashMap::new();
        valid.insert("GTMCP_OK".to_owned(), "a=b".to_owned());
        assert!(validate_env_map(&valid).is_ok());
    }

    #[test]
    fn test_resolve_command_program_handles_relative_slash_paths() {
        #[cfg(windows)]
        let (cwd, abs_prog) = (
            PathBuf::from(r"C:\work\job"),
            r"C:\Windows\System32\cmd.exe",
        );
        #[cfg(not(windows))]
        let (cwd, abs_prog) = (PathBuf::from("/tmp/work/job"), "/bin/sh");

        assert_eq!(resolve_command_program("sh", &cwd), "sh");
        assert_eq!(resolve_command_program(abs_prog, &cwd), abs_prog);
        assert_eq!(
            resolve_command_program("./show", &cwd),
            cwd.join("./show").to_string_lossy()
        );
        assert_eq!(
            resolve_command_program("bin/show", &cwd),
            cwd.join("bin/show").to_string_lossy()
        );
        assert_eq!(
            resolve_command_program("../other/show", &cwd),
            cwd.join("../other/show").to_string_lossy()
        );
        assert_eq!(
            resolve_command_program("./show/", &cwd),
            cwd.join("./show/").to_string_lossy()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_interact_high_throughput_streaming_never_drops_bytes() {
        let python_bin = which::which("python3")
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "python3".to_owned());
        // 复现 300 块 * 4096 字符 + "END"（总计 1,228,803 字符）的高速连续输出场景。
        let script = concat!(
            "import sys; ",
            "[sys.stdout.write(f'{i:04d}' + 'A' * 4092) for i in range(300)]; ",
            "sys.stdout.write('END'); sys.stdout.flush()",
        );
        let cmd = format!(
            "{} -u -c {}",
            shell_words::quote(&python_bin),
            shell_words::quote(script),
        );

        let manager = SessionManager::new();
        let (info, initial, _) = manager
            .open_session(OpenSessionOptions {
                command: Some(cmd),
                ready_timeout: 0.0,
                settle_ms: 0,
                ..Default::default()
            })
            .await
            .expect("打开高速流测试会话失败");
        let session = manager
            .get(&info.session_id)
            .await
            .expect("获取高速流会话失败");

        let mut collected = initial;
        for _ in 0..400 {
            if collected.contains("END") {
                break;
            }
            let chunk = session
                .interact(InteractOptions {
                    input_text: String::new(),
                    wait_for: Some("A{128}|END".to_owned()),
                    timeout: 5.0,
                    settle_ms: 0,
                    strip_ansi: true,
                    max_chars: 0,
                    ..Default::default()
                })
                .await
                .expect("分段读取高速流失败");
            assert!(!chunk.truncated, "未超过 2M 缓冲区不应标记 truncated");
            collected.push_str(&chunk.output);
            if chunk.eof && chunk.output.is_empty() {
                break;
            }
        }

        // 读尽残留尾片确保完整收集。
        let tail = session
            .interact(InteractOptions {
                input_text: String::new(),
                timeout: 1.0,
                settle_ms: 50,
                strip_ansi: true,
                max_chars: 0,
                ..Default::default()
            })
            .await
            .expect("读取高速流尾部失败");
        assert!(!tail.truncated);
        collected.push_str(&tail.output);

        assert_eq!(collected.chars().count(), 300 * 4096 + 3);
        assert!(collected.starts_with("0000AAAA"));
        assert!(collected.ends_with("END"));
        for i in [0usize, 1, 149, 299] {
            let prefix = format!("{i:04}");
            assert_eq!(
                &collected[i * 4096..i * 4096 + 4],
                prefix,
                "第 {i} 块偏移处数据缺失或错位"
            );
        }

        manager.close_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_relative_cwd_and_slash_command_resolution() {
        use std::os::unix::fs::PermissionsExt;

        let tmp_dir = tempfile::tempdir().expect("创建临时目录失败");
        let job_dir = tmp_dir.path().join("job");
        let nested_job_dir = job_dir.join("job");
        let job_bin_dir = job_dir.join("bin");
        let path_dir = tmp_dir.path().join("path_root");
        let path_bin_dir = path_dir.join("bin");
        std::fs::create_dir_all(&nested_job_dir).expect("创建 nested 目录失败");
        std::fs::create_dir_all(&job_bin_dir).expect("创建 job/bin 目录失败");
        std::fs::create_dir_all(&path_bin_dir).expect("创建 path_root/bin 目录失败");

        let write_exec = |path: &Path, tag: &str| {
            std::fs::write(path, format!("#!/bin/sh\nprintf '%s' '{tag}'\n"))
                .expect("写入可执行脚本失败");
            let mut perms = std::fs::metadata(path).expect("读取权限失败").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).expect("设置执行权限失败");
        };

        write_exec(&job_dir.join("show"), "expected-direct");
        write_exec(&nested_job_dir.join("show"), "wrong-nested");
        write_exec(&job_bin_dir.join("show"), "expected-bin");
        write_exec(&path_bin_dir.join("show"), "wrong-path");

        let cur_dir = std::env::current_dir().expect("获取当前目录失败");
        // 构造相对于当前目录的 `cwd`（通过 ../.. 跳到临时目录，避免修改全局进程 cwd 干扰并行测试）。
        let mut rel_to_job = PathBuf::new();
        for _ in cur_dir.components() {
            rel_to_job.push("..");
        }
        let stripped_job = job_dir.strip_prefix("/").expect("Unix 临时目录应以 / 开头");
        rel_to_job.push(stripped_job);
        let rel_cwd_str = rel_to_job.to_string_lossy().into_owned();
        let abs_cwd_str = job_dir.to_string_lossy().into_owned();

        let mut env_with_path = HashMap::new();
        let orig_path = std::env::var("PATH").unwrap_or_default();
        env_with_path.insert(
            "PATH".to_owned(),
            format!("{}:{orig_path}", path_dir.display()),
        );

        let manager = SessionManager::new();

        // 1. 相对 cwd + "./show" 必须执行 job/show，不得错拼成 job/job/show。
        let (_, out_rel_dot, _) = manager
            .open_session(OpenSessionOptions {
                command: Some("./show".to_owned()),
                cwd: Some(rel_cwd_str.clone()),
                env: Some(env_with_path.clone()),
                ready_timeout: 2.0,
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("相对 cwd 执行 ./show 失败");
        assert_eq!(out_rel_dot, "expected-direct");

        // 2. 相对 cwd + "bin/show" 必须执行 job/bin/show，不得被 PATH 中的 bin/show 劫持。
        let (_, out_rel_bin, _) = manager
            .open_session(OpenSessionOptions {
                command: Some("bin/show".to_owned()),
                cwd: Some(rel_cwd_str),
                env: Some(env_with_path.clone()),
                ready_timeout: 2.0,
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("相对 cwd 执行 bin/show 失败");
        assert_eq!(out_rel_bin, "expected-bin");

        // 3. 绝对 cwd + "bin/show" 同样必须执行 job/bin/show。
        let (_, out_abs_bin, _) = manager
            .open_session(OpenSessionOptions {
                command: Some("bin/show".to_owned()),
                cwd: Some(abs_cwd_str),
                env: Some(env_with_path),
                ready_timeout: 2.0,
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("绝对 cwd 执行 bin/show 失败");
        assert_eq!(out_abs_bin, "expected-bin");

        manager.close_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_unix_signal_exit_codes_preserve_negative_numbers() {
        let manager = SessionManager::new();
        for (sig_name, expected_code) in [
            ("TERM", -i64::from(libc::SIGTERM)),
            ("KILL", -i64::from(libc::SIGKILL)),
            ("INT", -i64::from(libc::SIGINT)),
        ] {
            let (info, _, ready) = manager
                .open_session(OpenSessionOptions {
                    command: Some(format!("/bin/sh -c 'kill -{sig_name} $$'")),
                    ready_timeout: 2.0,
                    settle_ms: 100,
                    ..Default::default()
                })
                .await
                .expect("打开信号测试会话失败");
            assert!(!ready);
            assert!(!info.alive);
            assert_eq!(
                info.exit_code,
                Some(expected_code),
                "信号 {sig_name} 应还原为负信号退出码 {expected_code}"
            );
            let close_code = manager
                .close_session(&info.session_id)
                .await
                .expect("关闭信号测试会话失败");
            assert_eq!(close_code, Some(expected_code));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_ring_buffer_overflow_marks_truncated_true() {
        let session = PtySession::new(
            "s-ring".to_owned(),
            "/bin/sh".to_owned(),
            None,
            ShellKind::Posix,
            DEFAULT_COLS,
            DEFAULT_ROWS,
            None,
            None,
            4096,
        );
        session.start().await.expect("启动小缓冲会话失败");
        let (_, ready) = session
            .wait_ready(None, 3.0, 100, DEFAULT_MAX_CHARS)
            .await
            .expect("等待小缓冲会话就绪失败");
        assert!(ready);

        // 输出远超 4096 字符缓冲容量并传 max_chars=0，truncated 仍必须如实为 true。
        let res = session
            .run(
                r#"python3 -c "print('HEAD_' + 'x' * 8000 + '_TAIL')""#,
                RunOptions {
                    max_chars: 0,
                    ..Default::default()
                },
            )
            .await
            .expect("执行超缓冲命令失败");
        assert_eq!(res.exit_code, Some(0));
        assert!(
            res.truncated,
            "内部滑动缓冲区裁剪发生后 truncated 必须为 true"
        );
        assert!(res.output.contains("_TAIL"));

        let _ = session.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_close_cleans_up_sigterm_ignoring_descendant_in_process_group() {
        let tmp_dir = tempfile::tempdir().expect("创建临时目录失败");
        let child_script = tmp_dir.path().join("ignore_term_child.py");
        let child_pid_file = tmp_dir.path().join("descendant.pid");
        let python_bin = which::which("python3")
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "python3".to_owned());

        std::fs::write(
            &child_script,
            concat!(
                "import os, signal, sys, time\n",
                "signal.signal(signal.SIGTERM, signal.SIG_IGN)\n",
                "with open(sys.argv[1], 'w', encoding='utf-8') as fh:\n",
                "    fh.write(str(os.getpid()))\n",
                "    fh.flush()\n",
                "time.sleep(60)\n",
            ),
        )
        .expect("写入忽略 SIGTERM 的子进程脚本失败");

        // 构造同进程组场景：父进程默认响应 SIGTERM 退出，子进程忽略 SIGTERM 继续存活。
        let cmd = format!(
            "/bin/sh -c {}",
            shell_words::quote(&format!(
                "{} -u {} {} & echo PARENT_READY; sleep 60",
                shell_words::quote(&python_bin),
                shell_words::quote(&child_script.to_string_lossy()),
                shell_words::quote(&child_pid_file.to_string_lossy()),
            )),
        );

        let manager = SessionManager::new();
        let (info, _, ready) = manager
            .open_session(OpenSessionOptions {
                command: Some(cmd),
                wait_for: Some("PARENT_READY".to_owned()),
                ready_timeout: 3.0,
                settle_ms: 50,
                ..Default::default()
            })
            .await
            .expect("打开后代清理测试会话失败");
        assert!(ready);

        // 等待后代进程写出 PID。
        let mut descendant_pid: libc::pid_t = 0;
        for _ in 0..60 {
            if let Ok(text) = std::fs::read_to_string(&child_pid_file)
                && let Ok(parsed) = text.trim().parse::<libc::pid_t>()
            {
                descendant_pid = parsed;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(descendant_pid > 0, "未读取到后代进程 PID");

        // 关闭会话：父进程响应 SIGTERM 退出后，同进程组中忽略 SIGTERM 的后代也必须被 SIGKILL 清净。
        manager
            .close_session(&info.session_id)
            .await
            .expect("关闭会话失败");

        let mut gone = false;
        for _ in 0..30 {
            // SAFETY: kill(pid, 0) 仅检测进程存活。
            let rc = unsafe { libc::kill(descendant_pid, 0) };
            if rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if !gone {
            // 测试失败前兜底清理避免残留测试进程。
            unsafe {
                let _ = libc::kill(descendant_pid, libc::SIGKILL);
            }
        }
        assert!(
            gone,
            "关闭会话后仍残留同进程组后代进程 PID {descendant_pid}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_symlink_dotdot_missing_and_trailing_slash_command_semantics() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let tmp_dir = tempfile::tempdir().expect("创建临时目录失败");
        let job_dir = tmp_dir.path().join("job");
        let real_dir = tmp_dir.path().join("real");
        let real_sub_dir = real_dir.join("sub");
        std::fs::create_dir_all(&job_dir).expect("创建 job 目录失败");
        std::fs::create_dir_all(&real_sub_dir).expect("创建 real/sub 目录失败");
        symlink(&real_sub_dir, job_dir.join("link")).expect("创建目录符号链接失败");

        let write_exec = |path: &Path, tag: &str| {
            std::fs::write(path, format!("#!/bin/sh\nprintf '%s' '{tag}'\n"))
                .expect("写入可执行脚本失败");
            let mut perms = std::fs::metadata(path).expect("读取权限失败").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).expect("设置执行权限失败");
        };
        write_exec(&job_dir.join("show"), "from-job");
        write_exec(&real_dir.join("show"), "from-real");

        let manager = SessionManager::new();

        // 1. cwd=job + "./link/../show" 必须遵循符号链接语义执行 real/show。
        let (_, out_link_cmd, _) = manager
            .open_session(OpenSessionOptions {
                command: Some("./link/../show".to_owned()),
                cwd: Some(job_dir.to_string_lossy().into_owned()),
                ready_timeout: 2.0,
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("通过符号链接执行 ./link/../show 失败");
        assert_eq!(out_link_cmd, "from-real");

        // 2. cwd=job/link/.. + "./show" 必须按真实文件系统解析 cwd 为 real 并执行 real/show。
        let (_, out_link_cwd, _) = manager
            .open_session(OpenSessionOptions {
                command: Some("./show".to_owned()),
                cwd: Some(job_dir.join("link/..").to_string_lossy().into_owned()),
                ready_timeout: 2.0,
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("通过符号链接 cwd 执行 ./show 失败");
        assert_eq!(out_link_cwd, "from-real");

        // 3. "./missing/../show" 不得绕过不存在目录而执行成功。
        assert!(
            manager
                .open_session(OpenSessionOptions {
                    command: Some("./missing/../show".to_owned()),
                    cwd: Some(job_dir.to_string_lossy().into_owned()),
                    ..Default::default()
                })
                .await
                .is_err(),
            "缺失中间目录 ./missing/../show 应拒绝执行"
        );

        // 4. "./show/" 尾斜杠指向普通文件应拒绝执行。
        assert!(
            manager
                .open_session(OpenSessionOptions {
                    command: Some("./show/".to_owned()),
                    cwd: Some(job_dir.to_string_lossy().into_owned()),
                    ..Default::default()
                })
                .await
                .is_err(),
            "普通文件带尾斜杠 ./show/ 应拒绝执行"
        );

        manager.close_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_interact_reports_truncated_when_ring_buffer_overflows_between_calls() {
        let session = PtySession::new(
            "s-inter-trunc".to_owned(),
            "/bin/sh".to_owned(),
            None,
            ShellKind::Posix,
            DEFAULT_COLS,
            DEFAULT_ROWS,
            None,
            None,
            4096,
        );
        session.start().await.expect("启动小缓冲交互会话失败");
        let (_, ready) = session
            .wait_ready(None, 3.0, 100, DEFAULT_MAX_CHARS)
            .await
            .expect("等待小缓冲交互会话就绪失败");
        assert!(ready);

        // 触发发完即返，随后让后台输出远超 4096 字符并提前结束于标志串。
        let send = session
            .interact(InteractOptions {
                input_text: r#"python3 -c "print('START_' + 'B' * 6000 + '_OVERFLOW_END')""#
                    .to_owned(),
                append_newline: true,
                settle_ms: 0,
                ..Default::default()
            })
            .await
            .expect("发送超缓冲命令失败");
        assert_eq!(send.output, "");

        // 等待后台全部输出落进环形缓冲（已触发 append_text 裁剪 read_cursor）。
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let ready_end = {
                let state = lock_unpoison(&session.state);
                state.buffer.contains("_OVERFLOW_END") && state.base_offset > 0
            };
            if ready_end {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // 延迟立即读取（settle_ms=0, max_chars=0）必须如实报告 truncated=true。
        let read_res = session
            .interact(InteractOptions {
                input_text: String::new(),
                settle_ms: 0,
                max_chars: 0,
                ..Default::default()
            })
            .await
            .expect("延迟读取超缓冲输出失败");
        assert!(
            read_res.truncated,
            "两次 interact 之间发生缓冲裁剪时必须报告 truncated=true"
        );
        assert!(read_res.output.contains("_OVERFLOW_END"));

        // 之后正常少量交互输出不应再误报 truncated=true。
        let normal = session
            .interact(InteractOptions {
                input_text: "echo CLEAN_AGAIN".to_owned(),
                append_newline: true,
                wait_for: Some("CLEAN_AGAIN".to_owned()),
                timeout: 3.0,
                max_chars: 0,
                ..Default::default()
            })
            .await
            .expect("后续正常交互失败");
        assert!(normal.matched);
        assert!(!normal.truncated);

        let _ = session.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_interact_does_not_report_eof_while_unconsumed_tail_remains() {
        let session = PtySession::new(
            "s-eof-race".to_owned(),
            "/bin/sh".to_owned(),
            None,
            ShellKind::Posix,
            DEFAULT_COLS,
            DEFAULT_ROWS,
            None,
            None,
            MAX_BUFFER_CHARS,
        );
        {
            let mut state = lock_unpoison(&session.state);
            state.append_text("PART_ONE\n");
        }

        // 模拟清洗快照期间，后台读线程并发追加尾块 "FINAL\n" 并收到 EOF。
        let state_ref = Arc::clone(&session.state);
        let injected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let injected_clone = Arc::clone(&injected);
        session.set_clean_hook(Arc::new(
            move |text, strip_ansi, fold_cr, initial_row, rows, cols| {
                if !injected_clone.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    let mut st = lock_unpoison(&state_ref);
                    st.append_text("FINAL\n");
                    st.eof = true;
                }
                clean_terminal_output(text, strip_ansi, fold_cr, initial_row, rows, cols)
            },
        ));

        let first = session
            .interact(InteractOptions {
                input_text: String::new(),
                settle_ms: 0,
                max_chars: 0,
                ..Default::default()
            })
            .await
            .expect("首次读取失败");
        assert_eq!(first.output, "PART_ONE\n");
        assert!(
            !first.eof,
            "缓冲区仍残留未消费尾块 FINAL 时不应提前报告 eof=true"
        );

        let second = session
            .interact(InteractOptions {
                input_text: String::new(),
                settle_ms: 0,
                max_chars: 0,
                ..Default::default()
            })
            .await
            .expect("二次续读尾块失败");
        assert_eq!(second.output, "FINAL\n");
        assert!(second.eof, "消费完全部数据并遇到 EOF 后应准确报告 eof=true");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_interact_in_call_overflow_does_not_repeat_truncated_on_next_read() {
        // 1. 正则等待模式：等待期间发生缓冲溢出，当次应报 truncated=true，下一次短输出不得重复报 truncated=true。
        let session = PtySession::new(
            "s-incall-trunc".to_owned(),
            "/bin/sh".to_owned(),
            None,
            ShellKind::Posix,
            DEFAULT_COLS,
            DEFAULT_ROWS,
            None,
            None,
            4096,
        );
        session.start().await.expect("启动小缓冲交互会话失败");
        let (_, ready) = session
            .wait_ready(None, 3.0, 100, DEFAULT_MAX_CHARS)
            .await
            .expect("等待小缓冲交互会话就绪失败");
        assert!(ready);

        let regex_res = session
            .interact(InteractOptions {
                input_text: r#"python3 -c "print('X' * 6000 + 'REGEX_' + 'DONE')""#.to_owned(),
                append_newline: true,
                wait_for: Some("REGEX_DONE".to_owned()),
                timeout: 3.0,
                max_chars: 0,
                ..Default::default()
            })
            .await
            .expect("正则等待超缓冲命令失败");
        assert!(regex_res.matched);
        assert!(
            regex_res.truncated,
            "正则等待期间溢出时本次必须报 truncated=true"
        );

        {
            let mut state = lock_unpoison(&session.state);
            state.append_text("NEXT");
        }
        let after_regex = session
            .interact(InteractOptions {
                input_text: String::new(),
                settle_ms: 0,
                max_chars: 0,
                ..Default::default()
            })
            .await
            .expect("正则模式后续短读失败");
        assert!(after_regex.output.contains("NEXT"));
        assert!(
            !after_regex.truncated,
            "已报告过的当次溢出不得在下一次完整短读中重复报 truncated=true"
        );

        // 2. 静默等待模式：等待期间发生缓冲溢出，当次应报 truncated=true，下一次短输出不得重复报 truncated=true。
        let settle_res = session
            .interact(InteractOptions {
                input_text: r#"python3 -c "print('Y' * 6000 + 'SETTLE_' + 'DONE')""#.to_owned(),
                append_newline: true,
                settle_ms: 250,
                timeout: 3.0,
                max_chars: 0,
                ..Default::default()
            })
            .await
            .expect("静默等待超缓冲命令失败");
        assert!(settle_res.output.contains("SETTLE_DONE"));
        assert!(
            settle_res.truncated,
            "静默等待期间溢出时本次必须报 truncated=true"
        );

        {
            let mut state = lock_unpoison(&session.state);
            state.append_text("NEXT");
        }
        let after_settle = session
            .interact(InteractOptions {
                input_text: String::new(),
                settle_ms: 0,
                max_chars: 0,
                ..Default::default()
            })
            .await
            .expect("静默模式后续短读失败");
        assert!(after_settle.output.contains("NEXT"));
        assert!(
            !after_settle.truncated,
            "静默模式已报告过的溢出不得在下一次完整短读中重复报 truncated=true"
        );

        let _ = session.close().await;

        // 3. 清洗快照期间若新数据继续涌入并冲刷掉消费终点之后的未读数据，下一次读取仍应准确报 truncated=true。
        let race_session = PtySession::new(
            "s-clean-overflow".to_owned(),
            "/bin/sh".to_owned(),
            None,
            ShellKind::Posix,
            DEFAULT_COLS,
            DEFAULT_ROWS,
            None,
            None,
            64,
        );
        {
            let mut state = lock_unpoison(&race_session.state);
            state.append_text("FIRST");
        }
        let state_ref = Arc::clone(&race_session.state);
        let injected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let injected_clone = Arc::clone(&injected);
        race_session.set_clean_hook(Arc::new(
            move |text, strip_ansi, fold_cr, initial_row, rows, cols| {
                if !injected_clone.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    let mut st = lock_unpoison(&state_ref);
                    st.append_text(&format!("{}TAIL", "Z".repeat(120)));
                }
                clean_terminal_output(text, strip_ansi, fold_cr, initial_row, rows, cols)
            },
        ));

        let first = race_session
            .interact(InteractOptions {
                input_text: String::new(),
                settle_ms: 0,
                max_chars: 0,
                ..Default::default()
            })
            .await
            .expect("并发溢出首次读取失败");
        assert_eq!(first.output, "FIRST");
        assert!(!first.truncated);

        let second = race_session
            .interact(InteractOptions {
                input_text: String::new(),
                settle_ms: 0,
                max_chars: 0,
                ..Default::default()
            })
            .await
            .expect("并发溢出二次读取失败");
        assert!(second.output.ends_with("TAIL"));
        assert!(
            second.truncated,
            "快照消费终点之后的未读数据在清洗期间被裁剪时，下次读取必须报告 truncated=true"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_wait_ready_ignores_ansi_only_startup_sequences_until_visible_output() {
        let manager = SessionManager::new();

        // 1. 先发送类似 ConPTY 初始化的纯 ANSI 模式与窗口标题序列，延迟超过 settle_ms 后再输出可见提示符；
        //    wait_ready 不得被纯 ANSI 序列提前触发返回空 initial_output。
        let (delayed_info, delayed_out, delayed_ready) = manager
            .open_session(OpenSessionOptions {
                command: Some(
                    "/bin/sh -c 'printf \"\\033[?9001h\\033[?1004h\\033[m\\033]0;powershell.exe\\007\\033[?25h\"; sleep 0.35; printf \"PROMPT_READY> \"; sleep 5'"
                        .to_owned(),
                ),
                ready_timeout: 3.0,
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("打开延迟可见输出会话失败");
        assert!(delayed_ready, "收到延迟可见提示符后应标记 ready=true");
        assert!(
            delayed_out.contains("PROMPT_READY>"),
            "initial_output 应等待并包含延迟出现的可见提示符，实际：{delayed_out:?}"
        );
        manager
            .close_session(&delayed_info.session_id)
            .await
            .expect("关闭延迟可见输出会话失败");

        // 2. 仅输出纯 ANSI 初始化序列随后挂起（无可见字符）时，应判定 ready=false 并给出未就绪警告。
        let (ansi_hang_info, ansi_hang_out, ansi_hang_ready) = manager
            .open_session(OpenSessionOptions {
                command: Some(
                    "/bin/sh -c 'printf \"\\033[?9001h\\033[?1004h\\033]0;hang\\007\\033[?25h\"; sleep 5'"
                        .to_owned(),
                ),
                ready_timeout: 0.4,
                settle_ms: 100,
                ..Default::default()
            })
            .await
            .expect("打开纯 ANSI 挂起会话失败");
        assert!(
            !ansi_hang_ready,
            "仅收到纯 ANSI 控制序列且无可见输出时不得误判为 ready=true"
        );
        assert!(
            ansi_hang_out.trim().is_empty(),
            "纯 ANSI 控制序列清洗后应为空，实际：{ansi_hang_out:?}"
        );
        assert!(
            ansi_hang_info.startup_warning.is_some(),
            "纯 ANSI 挂起会话应返回未就绪警告"
        );
        manager
            .close_session(&ansi_hang_info.session_id)
            .await
            .expect("关闭纯 ANSI 挂起会话失败");
    }
}
