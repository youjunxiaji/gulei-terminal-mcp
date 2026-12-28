//! 复用本机 SSH 配置的受控文件传输模块（scp / rsync + SHA256 校验）。

use std::fmt::Write as _;
use std::future::Future;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

/// 非交互式 SSH 批处理选项，避免阻塞等待密码或长时间卡死连接。
const SSH_BATCH_OPTIONS: &[&str] = &["-o", "BatchMode=yes", "-o", "ConnectTimeout=15"];

/// GNU rsync >= 3.2.4 默认自行转义远端参数，注入该环境变量统一为由远端 Shell 解析的传统语义。
/// 这样 `quote_rsync_remote_path` 在 openrsync、旧版与新版 rsync 下行为保持一致，其余版本会忽略该变量。
const RSYNC_OLD_ARGS_KEY: &str = "RSYNC_OLD_ARGS";
const RSYNC_OLD_ARGS_VALUE: &str = "1";

/// 文件 SHA256 流式分块读取缓冲区大小（64KB）。
const SHA256_BUFFER_BYTES: usize = 65_536;

/// 远端 SHA256 校验单次超时上限（秒）。
const MAX_VERIFY_TIMEOUT_SECS: f64 = 30.0;

/// 远端不支持校验时附加错误片段的最大字符数。
const MAX_VERIFY_ERROR_CHARS: usize = 200;

/// 最小命令执行超时时长（秒）。
const MIN_COMMAND_TIMEOUT_SECS: f64 = 1.0;

/// 最大命令执行超时时长（秒），防止极端浮点值触发 `Duration::from_secs_f64` panic。
const MAX_COMMAND_TIMEOUT_SECS: f64 = 31_536_000.0;

/// 文件传输方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum TransferDirection {
    Push,
    Pull,
}

/// 文件传输工具类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum TransferMethod {
    Scp,
    Rsync,
}

impl TransferMethod {
    /// 返回传输工具的小写命令名。
    fn as_str(self) -> &'static str {
        match self {
            Self::Scp => "scp",
            Self::Rsync => "rsync",
        }
    }
}

/// 文件上传或下载执行结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TransferResult {
    pub direction: TransferDirection,
    pub host: String,
    pub local_path: String,
    pub remote_path: String,
    pub method: TransferMethod,
    pub files_transferred: Option<u64>,
    pub bytes_transferred: Option<u64>,
    pub sha256: Option<String>,
    pub verified: Option<bool>,
    pub verify_note: Option<String>,
    pub duration_ms: u64,
    pub detail: String,
}

/// 上传文件或目录的参数集合。
#[derive(Debug, Clone)]
pub struct FilePushOptions {
    pub host: String,
    pub local_path: String,
    pub remote_path: String,
    pub recursive: bool,
    pub use_rsync: bool,
    pub verify_checksum: bool,
    pub timeout: f64,
}

/// 下载文件或目录的参数集合。
#[derive(Debug, Clone)]
pub struct FilePullOptions {
    pub host: String,
    pub remote_path: String,
    pub local_path: String,
    pub recursive: bool,
    pub use_rsync: bool,
    pub verify_checksum: bool,
    pub timeout: f64,
}

/// 文件传输可预期业务错误。
#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error("{0}")]
    InvalidInput(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Timeout(String),
    #[error("{0}")]
    Runtime(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

/// 子进程输出三元组。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// 异步子进程执行抽象（便于测试注入模拟 scp/rsync/ssh）。
pub trait CommandRunner: Send + Sync {
    /// 非 Shell 方式执行子进程，注入 `RSYNC_OLD_ARGS=1` 并应用超时强制回收。
    fn run<'a>(
        &'a self,
        argv: &'a [String],
        timeout: f64,
    ) -> Pin<Box<dyn Future<Output = Result<CommandOutput, TransferError>> + Send + 'a>>;

    /// 检查本地命令是否存在于 PATH（默认使用 `which::which`）。
    fn command_exists(&self, program: &str) -> bool {
        which::which(program).is_ok()
    }
}

/// 默认系统子进程执行器。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemCommandRunner;

impl CommandRunner for SystemCommandRunner {
    fn run<'a>(
        &'a self,
        argv: &'a [String],
        timeout: f64,
    ) -> Pin<Box<dyn Future<Output = Result<CommandOutput, TransferError>> + Send + 'a>> {
        Box::pin(async move {
            let Some((program, args)) = argv.split_first() else {
                return Err(TransferError::InvalidInput("执行命令不能为空".to_owned()));
            };

            let mut cmd = Command::new(program);
            cmd.args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .env(RSYNC_OLD_ARGS_KEY, RSYNC_OLD_ARGS_VALUE)
                .kill_on_drop(true);
            #[cfg(unix)]
            cmd.process_group(0);

            let mut child = cmd.spawn()?;
            #[cfg(unix)]
            let child_pid = child.id();
            let mut child_stdout = child.stdout.take();
            let mut child_stderr = child.stderr.take();

            let effective_secs = if timeout.is_finite() {
                timeout.clamp(MIN_COMMAND_TIMEOUT_SECS, MAX_COMMAND_TIMEOUT_SECS)
            } else {
                MIN_COMMAND_TIMEOUT_SECS
            };
            let effective_timeout = Duration::from_secs_f64(effective_secs);

            let wait_future = async {
                let read_stdout = async {
                    let mut buf = Vec::new();
                    if let Some(ref mut out) = child_stdout {
                        out.read_to_end(&mut buf).await?;
                    }
                    Ok::<Vec<u8>, std::io::Error>(buf)
                };
                let read_stderr = async {
                    let mut buf = Vec::new();
                    if let Some(ref mut err) = child_stderr {
                        err.read_to_end(&mut buf).await?;
                    }
                    Ok::<Vec<u8>, std::io::Error>(buf)
                };

                let (status, stdout_res, stderr_res) =
                    tokio::join!(child.wait(), read_stdout, read_stderr);
                let status = status?;
                let stdout_bytes = stdout_res?;
                let stderr_bytes = stderr_res?;
                Ok::<(std::process::ExitStatus, Vec<u8>, Vec<u8>), std::io::Error>((
                    status,
                    stdout_bytes,
                    stderr_bytes,
                ))
            };

            let (status, stdout_bytes, stderr_bytes) =
                match tokio::time::timeout(effective_timeout, wait_future).await {
                    Ok(result) => result?,
                    Err(_) => {
                        #[cfg(unix)]
                        if let Some(pid) = child_pid
                            && let Ok(pgid) = libc::pid_t::try_from(pid)
                        {
                            // SAFETY: 子进程通过 `process_group(0)` 独立成组，超时时强杀整组防止残留 ssh 后代进程。
                            unsafe {
                                let _ = libc::killpg(pgid, libc::SIGKILL);
                            }
                        }
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        let preview = argv.iter().take(3).cloned().collect::<Vec<_>>().join(" ");
                        return Err(TransferError::Timeout(format!(
                            "命令执行超时（>{timeout}s）：{preview}"
                        )));
                    }
                };

            let exit_code = exit_status_code(status);
            let stdout = String::from_utf8_lossy(&stdout_bytes).trim().to_owned();
            let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_owned();
            Ok(CommandOutput {
                exit_code,
                stdout,
                stderr,
            })
        })
    }
}

/// 提取子进程退出码，在 Unix 信号终止时返回负信号编号，无法获取时返回 `-1`。
fn exit_status_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .or_else(|| status.signal().map(|sig| -sig))
            .unwrap_or(-1)
    }
    #[cfg(not(unix))]
    {
        status.code().unwrap_or(-1)
    }
}

/// 返回默认系统子进程执行器实例。
pub fn default_runner() -> Arc<dyn CommandRunner> {
    Arc::new(SystemCommandRunner)
}

/// 使用默认系统子进程执行器上传本地文件或目录到远程主机。
pub async fn file_push(options: FilePushOptions) -> Result<TransferResult, TransferError> {
    file_push_with_runner(options, &SystemCommandRunner).await
}

/// 使用自定义子进程执行器上传本地文件或目录到远程主机。
pub async fn file_push_with_runner(
    options: FilePushOptions,
    runner: &dyn CommandRunner,
) -> Result<TransferResult, TransferError> {
    let started = Instant::now();
    let clean_host = validate_host(&options.host)?;
    let clean_remote = validate_remote_path(&options.remote_path)?;
    let src = resolve_local_path(&options.local_path)?;

    if !src.exists() {
        return Err(TransferError::NotFound(format!(
            "本地路径不存在：{}",
            src.display()
        )));
    }
    let is_dir = src.is_dir();
    if is_dir && !options.recursive {
        return Err(TransferError::InvalidInput(format!(
            "本地路径是目录，请设置 recursive=True：{}",
            src.display()
        )));
    }

    // 保留调用方传入的尾部斜杠语义（rsync 同步目录内容时依赖尾斜杠）。
    let src_str = src.to_string_lossy().into_owned();
    let local_arg =
        if is_dir && options.local_path.ends_with(['/', '\\']) && !src_str.ends_with(['/', '\\']) {
            format!("{src_str}/")
        } else {
            src_str.clone()
        };

    let (argv, method) = build_transfer_argv(
        TransferDirection::Push,
        &clean_host,
        &local_arg,
        &clean_remote,
        options.recursive,
        options.use_rsync,
        runner,
    )?;
    let output = runner.run(&argv, options.timeout).await?;
    if output.exit_code != 0 {
        return Err(TransferError::Runtime(format_transfer_error(
            method,
            "上传",
            output.exit_code,
            &output.stdout,
            &output.stderr,
        )));
    }

    let files_transferred: Option<u64>;
    let bytes_transferred: Option<u64>;
    let mut sha256: Option<String> = None;
    let mut verified: Option<bool> = None;
    let mut verify_note: Option<String> = None;

    if is_dir {
        let (files, bytes) = measure_directory(src.clone()).await?;
        files_transferred = Some(files);
        bytes_transferred = Some(bytes);
    } else {
        files_transferred = Some(1);
        bytes_transferred = Some(std::fs::metadata(&src)?.len());
        if options.verify_checksum {
            let local_hash = sha256_file(src.clone()).await?;
            sha256 = Some(local_hash.clone());
            let filename_hint = src
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let (remote_hash, note) = remote_sha256(
                &clean_host,
                &clean_remote,
                &filename_hint,
                options.timeout,
                runner,
            )
            .await?;
            if let Some(remote_hash) = remote_hash {
                if remote_hash != local_hash {
                    return Err(TransferError::Runtime(format!(
                        "上传后 SHA256 校验不一致：本地 {local_hash} != 远端 {remote_hash}"
                    )));
                }
                verified = Some(true);
            } else {
                verify_note = note;
            }
        }
    }

    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let detail = if !output.stdout.is_empty() {
        output.stdout
    } else if !output.stderr.is_empty() {
        output.stderr
    } else if is_dir {
        format!(
            "已通过 {} 上传目录至 {clean_host}:{clean_remote}（{} 个文件，共 {} 字节）",
            method.as_str(),
            files_transferred.unwrap_or(0),
            bytes_transferred.unwrap_or(0),
        )
    } else {
        format!(
            "已通过 {} 上传至 {clean_host}:{clean_remote}",
            method.as_str()
        )
    };

    Ok(TransferResult {
        direction: TransferDirection::Push,
        host: clean_host,
        local_path: src_str,
        remote_path: clean_remote,
        method,
        files_transferred,
        bytes_transferred,
        sha256,
        verified,
        verify_note,
        duration_ms,
        detail,
    })
}

/// 使用默认系统子进程执行器从远程主机下载文件或目录到本地。
pub async fn file_pull(options: FilePullOptions) -> Result<TransferResult, TransferError> {
    file_pull_with_runner(options, &SystemCommandRunner).await
}

/// 使用自定义子进程执行器从远程主机下载文件或目录到本地。
pub async fn file_pull_with_runner(
    options: FilePullOptions,
    runner: &dyn CommandRunner,
) -> Result<TransferResult, TransferError> {
    let started = Instant::now();
    let clean_host = validate_host(&options.host)?;
    let clean_remote = validate_remote_path(&options.remote_path)?;
    let dst = resolve_local_path(&options.local_path)?;

    let target_is_existing_dir = dst.exists() && dst.is_dir();
    let dst_is_dir_before_transfer =
        options.local_path.ends_with(['/', '\\']) || target_is_existing_dir;
    let dir_to_create = if dst_is_dir_before_transfer {
        dst.as_path()
    } else {
        dst.parent().unwrap_or(dst.as_path())
    };
    let created_dirs = mkdir_tracking(dir_to_create)?;
    let mut cleanup_guard = CreatedDirsGuard::new(created_dirs);

    let dst_str = dst.to_string_lossy().into_owned();
    let (argv, method) = build_transfer_argv(
        TransferDirection::Pull,
        &clean_host,
        &dst_str,
        &clean_remote,
        options.recursive,
        options.use_rsync,
        runner,
    )?;
    let output = runner.run(&argv, options.timeout).await?;
    if output.exit_code != 0 {
        return Err(TransferError::Runtime(format_transfer_error(
            method,
            "下载",
            output.exit_code,
            &output.stdout,
            &output.stderr,
        )));
    }
    cleanup_guard.disarm();

    let remote_name = remote_basename(&clean_remote);
    let nested = (!remote_name.is_empty()).then(|| dst.join(&remote_name));
    let mut resolved_file: Option<PathBuf> = None;
    let mut resolved_dir: Option<PathBuf> = None;

    if dst.is_file() {
        resolved_file = Some(dst.clone());
    } else if dst.is_dir() {
        let expects_nested = nested.is_some()
            && ((method == TransferMethod::Rsync && !clean_remote.ends_with(['/', '\\']))
                || (method == TransferMethod::Scp && dst_is_dir_before_transfer));
        if options.recursive
            && expects_nested
            && let Some(ref nested_path) = nested
            && nested_path.is_dir()
        {
            resolved_dir = Some(nested_path.clone());
        } else if let Some(ref nested_path) = nested
            && nested_path.is_file()
            && (!options.recursive || expects_nested)
        {
            resolved_file = Some(nested_path.clone());
        } else {
            resolved_dir = Some(dst.clone());
        }
    }

    let mut files_transferred: Option<u64> = None;
    let mut bytes_transferred: Option<u64> = None;
    let mut sha256: Option<String> = None;
    let mut verified: Option<bool> = None;
    let mut verify_note: Option<String> = None;

    if let Some(ref file_path) = resolved_file {
        files_transferred = Some(1);
        bytes_transferred = Some(std::fs::metadata(file_path)?.len());
        if options.verify_checksum {
            let local_hash = sha256_file(file_path.clone()).await?;
            sha256 = Some(local_hash.clone());
            let filename_hint = file_path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let (remote_hash, note) = remote_sha256(
                &clean_host,
                &clean_remote,
                &filename_hint,
                options.timeout,
                runner,
            )
            .await?;
            if let Some(remote_hash) = remote_hash {
                if remote_hash != local_hash {
                    return Err(TransferError::Runtime(format!(
                        "下载后 SHA256 校验不一致：本地 {local_hash} != 远端 {remote_hash}"
                    )));
                }
                verified = Some(true);
            } else {
                verify_note = note;
            }
        }
    } else if let Some(ref dir_path) = resolved_dir
        && dir_path.is_dir()
    {
        let (files, bytes) = measure_directory(dir_path.clone()).await?;
        files_transferred = Some(files);
        bytes_transferred = Some(bytes);
    }

    let final_local = resolved_file
        .as_ref()
        .or(resolved_dir.as_ref())
        .unwrap_or(&dst);
    let final_local_str = final_local.to_string_lossy().into_owned();
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let detail = if !output.stdout.is_empty() {
        output.stdout
    } else if !output.stderr.is_empty() {
        output.stderr
    } else if resolved_dir.is_some() {
        format!(
            "已通过 {} 下载目录至 {final_local_str}（{} 个文件，共 {} 字节）",
            method.as_str(),
            files_transferred.unwrap_or(0),
            bytes_transferred.unwrap_or(0),
        )
    } else {
        format!("已通过 {} 下载至 {final_local_str}", method.as_str())
    };

    Ok(TransferResult {
        direction: TransferDirection::Pull,
        host: clean_host,
        local_path: final_local_str,
        remote_path: clean_remote,
        method,
        files_transferred,
        bytes_transferred,
        sha256,
        verified,
        verify_note,
        duration_ms,
        detail,
    })
}

/// 校验远程主机名或 SSH 配置别名，防止参数注入。
fn validate_host(host: &str) -> Result<String, TransferError> {
    let cleaned = host.trim();
    if cleaned.is_empty() {
        return Err(TransferError::InvalidInput("远程主机名不能为空".to_owned()));
    }
    if cleaned.starts_with('-') {
        return Err(TransferError::InvalidInput(format!(
            "远程主机名不能以 '-' 开头：{cleaned}"
        )));
    }
    if cleaned
        .chars()
        .any(|ch| ch.is_whitespace() || (ch as u32) < 32)
    {
        return Err(TransferError::InvalidInput(format!(
            "远程主机名包含非法空白或控制字符：{cleaned:?}"
        )));
    }
    Ok(cleaned.to_owned())
}

/// 校验远程路径合法性。
fn validate_remote_path(remote_path: &str) -> Result<String, TransferError> {
    let cleaned = remote_path.trim();
    if cleaned.is_empty() {
        return Err(TransferError::InvalidInput("远程路径不能为空".to_owned()));
    }
    if remote_path.contains(['\0', '\r', '\n']) {
        return Err(TransferError::InvalidInput(
            "远程路径包含非法控制字符".to_owned(),
        ));
    }
    Ok(cleaned.to_owned())
}

/// 按 POSIX Shell 规则安全引用字符串（等效 Python `shlex.quote`）。
fn posix_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_owned();
    }
    let is_safe = value.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
            )
    });
    if is_safe {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// 构造在远端 POSIX Shell 中安全且支持 `~/` 展开的路径表达式。
fn quote_remote_posix_path(remote_path: &str) -> String {
    if remote_path == "~" {
        return "\"$HOME\"".to_owned();
    }
    if let Some(rest) = remote_path.strip_prefix("~/") {
        return format!("\"$HOME/\"{}", posix_quote(rest));
    }
    posix_quote(remote_path)
}

/// 按远端 Shell 传统解析语义转义 rsync 远端路径，并保留 `~/` 展开。
///
/// 依赖子进程环境中的 `RSYNC_OLD_ARGS=1`，确保新版 GNU rsync 不再二次转义。
fn quote_rsync_remote_path(remote_path: &str) -> String {
    if remote_path == "~" {
        return "~".to_owned();
    }
    if let Some(rest) = remote_path.strip_prefix("~/") {
        return format!("~/{}", posix_quote(rest));
    }
    posix_quote(remote_path)
}

/// 从远端 POSIX 或 Windows 路径中提取末尾文件名。
fn remote_basename(remote_path: &str) -> String {
    let normalized = remote_path.replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some((_, name)) => name.to_owned(),
        None => trimmed.to_owned(),
    }
}

/// 展开 `~` / `~/` 并将本地路径规范化为绝对路径（目标尚不存在时也能正确规范化）。
fn resolve_local_path(raw: &str) -> Result<PathBuf, TransferError> {
    let expanded = expand_tilde(raw)?;
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()?.join(expanded)
    };

    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => resolved.push(prefix.as_os_str()),
            Component::RootDir => resolved.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(part) => {
                resolved.push(part);
                if let Ok(canonical) = std::fs::canonicalize(&resolved) {
                    resolved = strip_verbatim_prefix(canonical);
                }
            }
        }
    }
    Ok(resolved)
}

/// 展开本地路径开头的 `~` 与 `~/`（剥离重复分隔符，防止 `~//abs` 丢弃主目录前缀）。
fn expand_tilde(raw: &str) -> Result<PathBuf, TransferError> {
    if raw == "~" {
        return dirs::home_dir()
            .ok_or_else(|| TransferError::Runtime("无法确定当前用户主目录".to_owned()));
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        let home = dirs::home_dir()
            .ok_or_else(|| TransferError::Runtime("无法确定当前用户主目录".to_owned()))?;
        #[cfg(windows)]
        let trimmed = rest.trim_start_matches(['/', '\\']);
        #[cfg(not(windows))]
        let trimmed = rest.trim_start_matches('/');
        return Ok(if trimmed.is_empty() {
            home
        } else {
            home.join(trimmed)
        });
    }
    #[cfg(windows)]
    if let Some(rest) = raw.strip_prefix("~\\") {
        let home = dirs::home_dir()
            .ok_or_else(|| TransferError::Runtime("无法确定当前用户主目录".to_owned()))?;
        let trimmed = rest.trim_start_matches(['/', '\\']);
        return Ok(if trimmed.is_empty() {
            home
        } else {
            home.join(trimmed)
        });
    }
    Ok(PathBuf::from(raw))
}

/// 在 Windows 下去除 `std::fs::canonicalize` 返回的 `\\?\` 逐字前缀，避免 scp/rsync 无法识别。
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

/// 构造包含退出码与完整输出详情的传输失败错误信息。
fn format_transfer_error(
    method: TransferMethod,
    action: &str,
    code: i32,
    stdout: &str,
    stderr: &str,
) -> String {
    let mut parts = Vec::new();
    if !stderr.is_empty() {
        parts.push(stderr);
    }
    if !stdout.is_empty() && stdout != stderr {
        parts.push(stdout);
    }
    if parts.is_empty() {
        format!("{} {}失败（退出码 {}）", method.as_str(), action, code)
    } else {
        format!(
            "{} {}失败（退出码 {}）：{}",
            method.as_str(),
            action,
            code,
            parts.join("\n")
        )
    }
}

/// 创建目标目录及其缺失父目录，并返回本次新建的目录列表（由深到浅）。
fn mkdir_tracking(target_dir: &Path) -> Result<Vec<PathBuf>, TransferError> {
    let mut created = Vec::new();
    let mut current = target_dir.to_path_buf();
    while !current.exists() {
        created.push(current.clone());
        match current.parent() {
            Some(parent) if parent != current => {
                current = parent.to_path_buf();
            }
            _ => break,
        }
    }
    if !created.is_empty() {
        std::fs::create_dir_all(target_dir)?;
    }
    Ok(created)
}

/// 在下载失败、超时或 Future 取消时自动清理本次新建空目录的 RAII 守卫。
struct CreatedDirsGuard {
    dirs: Vec<PathBuf>,
    armed: bool,
}

impl CreatedDirsGuard {
    fn new(dirs: Vec<PathBuf>) -> Self {
        Self { dirs, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CreatedDirsGuard {
    fn drop(&mut self) {
        if self.armed {
            cleanup_empty_dirs(&self.dirs);
        }
    }
}

/// 按由深到浅顺序清理本次调用新建且仍为空的目录，不触碰已有目录或非空目录。
fn cleanup_empty_dirs(created_dirs: &[PathBuf]) {
    let Some(deepest) = created_dirs.first() else {
        return;
    };
    if std::fs::symlink_metadata(deepest).is_ok_and(|meta| meta.file_type().is_dir()) {
        let mut sub_dirs = Vec::new();
        if collect_empty_subdirs(deepest, &mut sub_dirs) {
            for sub in sub_dirs {
                let _ = std::fs::remove_dir(sub);
            }
        }
    }
    for directory in created_dirs {
        if std::fs::remove_dir(directory).is_err() {
            break;
        }
    }
}

/// 递归收集目录树下全部真实子目录（由深到浅），发现任何文件、符号链接或读取错误时立即放弃。
fn collect_empty_subdirs(dir: &Path, sub_dirs: &mut Vec<PathBuf>) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry_res in entries {
        let Ok(entry) = entry_res else {
            return false;
        };
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            return false;
        };
        let file_type = meta.file_type();
        if file_type.is_symlink() || !file_type.is_dir() {
            return false;
        }
        if !collect_empty_subdirs(&path, sub_dirs) {
            return false;
        }
        sub_dirs.push(path);
    }
    true
}

/// 在阻塞线程池中递归统计目录内文件总数与总字节数（不跟随符号链接）。
async fn measure_directory(directory: PathBuf) -> Result<(u64, u64), TransferError> {
    tokio::task::spawn_blocking(move || measure_directory_sync(&directory))
        .await
        .map_err(|err| TransferError::Runtime(format!("统计目录任务异常：{err}")))
}

/// 同步递归统计目录内文件总数与总字节数（不跟随符号链接）。
fn measure_directory_sync(directory: &Path) -> (u64, u64) {
    let mut file_count: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut stack = vec![directory.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry_res in entries {
            let Ok(entry) = entry_res else {
                continue;
            };
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let file_type = meta.file_type();
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_symlink() {
                // 与 Python os.walk(followlinks=False) 对齐：指向目录的符号链接不跟随也不计为文件。
                if std::fs::metadata(&path).is_ok_and(|target| target.is_dir()) {
                    continue;
                }
                file_count += 1;
                total_bytes += meta.len();
            } else {
                file_count += 1;
                total_bytes += meta.len();
            }
        }
    }

    (file_count, total_bytes)
}

/// 在阻塞线程池中流式计算本地文件的 SHA256 摘要。
async fn sha256_file(path: PathBuf) -> Result<String, TransferError> {
    tokio::task::spawn_blocking(move || sha256_file_sync(&path))
        .await
        .map_err(|err| TransferError::Runtime(format!("计算 SHA256 任务异常：{err}")))?
}

/// 以 64KB 固定分块同步流式计算本地文件的小写十六进制 SHA256 摘要。
fn sha256_file_sync(path: &Path) -> Result<String, TransferError> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; SHA256_BUFFER_BYTES];
    loop {
        let read_bytes = file.read(&mut buf)?;
        if read_bytes == 0 {
            break;
        }
        hasher.update(&buf[..read_bytes]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest.iter() {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

/// 判断字符串是否为合法的 64 位十六进制 SHA256 摘要。
fn is_valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 提取多行文本中最后一条非空且已去除首尾空白的行。
fn last_non_empty_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or("")
}

/// 转义 PowerShell 单引号字面量中的单引号。
fn escape_ps_single_quoted(value: &str) -> String {
    value.replace('\'', "''")
}

/// 构造通过 PowerShell `-EncodedCommand` 查询远端单文件 SHA256 的命令参数。
fn build_powershell_sha256_args(remote_path: &str, filename_hint: &str) -> Vec<String> {
    let path_assign = if remote_path == "~" {
        "$p = $HOME".to_owned()
    } else if let Some(rest) = remote_path
        .strip_prefix("~/")
        .or_else(|| remote_path.strip_prefix("~\\"))
    {
        format!("$p = Join-Path $HOME '{}'", escape_ps_single_quoted(rest))
    } else {
        format!("$p = '{}'", escape_ps_single_quoted(remote_path))
    };

    let name_escaped = escape_ps_single_quoted(filename_hint);
    let script = format!(
        concat!(
            "[Console]::OutputEncoding = [Text.Encoding]::UTF8\n",
            "{path_assign}\n",
            "if (Test-Path -LiteralPath $p -PathType Container) {{\n",
            "    $p = Join-Path $p '{name_escaped}'\n",
            "}}\n",
            "if (-not (Test-Path -LiteralPath $p -PathType Leaf)) {{\n",
            "    Write-Output '__MISSING__'\n",
            "    exit 2\n",
            "}}\n",
            "(Get-FileHash -Algorithm SHA256 -LiteralPath $p).Hash.ToLowerInvariant()\n",
        ),
        path_assign = path_assign,
        name_escaped = name_escaped,
    );
    let utf16_le: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let encoded = BASE64_STANDARD.encode(utf16_le);
    vec![
        "powershell".to_owned(),
        "-NoProfile".to_owned(),
        "-NonInteractive".to_owned(),
        "-EncodedCommand".to_owned(),
        encoded,
    ]
}

/// 通过本机 ssh 查询远端单文件的 SHA256，兼容 Linux/macOS 与 Windows PowerShell。
async fn remote_sha256(
    host: &str,
    remote_path: &str,
    filename_hint: &str,
    timeout: f64,
    runner: &dyn CommandRunner,
) -> Result<(Option<String>, Option<String>), TransferError> {
    let path_expr = quote_remote_posix_path(remote_path);
    let name_quoted = posix_quote(filename_hint);
    let remote_cmd = format!(
        concat!(
            "p={path_expr}; ",
            r#"[ -d "$p" ] && p="$p/"{name_quoted}; "#,
            r#"if [ ! -f "$p" ]; then echo "__MISSING__"; exit 2; fi; "#,
            "if command -v sha256sum >/dev/null 2>&1; then ",
            r#"sha256sum -- "$p" | awk '{{print $1}}'; "#,
            "elif command -v shasum >/dev/null 2>&1; then ",
            r#"shasum -a 256 -- "$p" | awk '{{print $1}}'; "#,
            "elif command -v python3 >/dev/null 2>&1; then ",
            r#"python3 -c 'import hashlib,sys; h=hashlib.sha256(); "#,
            r#"f=open(sys.argv[1],"rb"); "#,
            r#"list(map(h.update,iter(lambda:f.read(65536),b""))); "#,
            r#"f.close(); print(h.hexdigest())' "$p"; "#,
            r#"else echo "__UNSUPPORTED__"; fi"#,
        ),
        path_expr = path_expr,
        name_quoted = name_quoted,
    );

    let mut argv = Vec::with_capacity(SSH_BATCH_OPTIONS.len() + 4);
    argv.push("ssh".to_owned());
    argv.extend(SSH_BATCH_OPTIONS.iter().map(|opt| (*opt).to_owned()));
    argv.push("--".to_owned());
    argv.push(host.to_owned());
    argv.push(remote_cmd);

    let verify_timeout = timeout.min(MAX_VERIFY_TIMEOUT_SECS);
    let output = runner.run(&argv, verify_timeout).await?;

    let last_line = last_non_empty_line(&output.stdout);
    if output.exit_code == 0 && is_valid_sha256(last_line) {
        return Ok((Some(last_line.to_ascii_lowercase()), None));
    }
    if last_line == "__MISSING__" {
        return Ok((None, Some(format!("远端未找到待校验文件：{remote_path}"))));
    }
    if last_line == "__UNSUPPORTED__" {
        return Ok((
            None,
            Some("远端缺少 sha256sum / shasum / python3，已跳过哈希校验".to_owned()),
        ));
    }

    // POSIX 校验不兼容时自动回退至 Windows PowerShell 原生 Get-FileHash。
    let ps_args = build_powershell_sha256_args(remote_path, filename_hint);
    let mut ps_argv = Vec::with_capacity(SSH_BATCH_OPTIONS.len() + 3 + ps_args.len());
    ps_argv.push("ssh".to_owned());
    ps_argv.extend(SSH_BATCH_OPTIONS.iter().map(|opt| (*opt).to_owned()));
    ps_argv.push("--".to_owned());
    ps_argv.push(host.to_owned());
    ps_argv.extend(ps_args);

    let ps_output = runner.run(&ps_argv, verify_timeout).await?;
    let ps_last = last_non_empty_line(&ps_output.stdout);
    if ps_output.exit_code == 0 && is_valid_sha256(ps_last) {
        return Ok((Some(ps_last.to_ascii_lowercase()), None));
    }
    if ps_last == "__MISSING__" {
        return Ok((None, Some(format!("远端未找到待校验文件：{remote_path}"))));
    }

    let clean_err = if !ps_output.stderr.is_empty() {
        ps_output.stderr.trim()
    } else {
        ps_output.stdout.trim()
    };
    if !clean_err.is_empty() && !clean_err.contains('\u{fffd}') {
        let truncated: String = clean_err.chars().take(MAX_VERIFY_ERROR_CHARS).collect();
        return Ok((
            None,
            Some(format!(
                "远端不支持自动 SHA256 校验，已跳过哈希校验（{truncated}）"
            )),
        ));
    }
    Ok((
        None,
        Some(format!(
            "远端不支持自动 SHA256 校验，已跳过哈希校验（退出码 {}）",
            ps_output.exit_code
        )),
    ))
}

/// 构造 `scp` 或 `rsync` 命令参数列表。
fn build_transfer_argv(
    direction: TransferDirection,
    host: &str,
    local_path: &str,
    remote_path: &str,
    recursive: bool,
    use_rsync: bool,
    runner: &dyn CommandRunner,
) -> Result<(Vec<String>, TransferMethod), TransferError> {
    if use_rsync {
        if !runner.command_exists("rsync") {
            return Err(TransferError::Runtime(
                "本机未找到 rsync 命令，请改用 scp（use_rsync=False）".to_owned(),
            ));
        }
        let rsync_remote_spec = format!("{host}:{}", quote_rsync_remote_path(remote_path));
        let ssh_cmd = format!("ssh {}", SSH_BATCH_OPTIONS.join(" "));
        let mut argv = vec![
            "rsync".to_owned(),
            "-az".to_owned(),
            "--stats".to_owned(),
            "-e".to_owned(),
            ssh_cmd,
            "--".to_owned(),
        ];
        match direction {
            TransferDirection::Push => {
                argv.push(local_path.to_owned());
                argv.push(rsync_remote_spec);
            }
            TransferDirection::Pull => {
                argv.push(rsync_remote_spec);
                argv.push(local_path.to_owned());
            }
        }
        return Ok((argv, TransferMethod::Rsync));
    }

    if !runner.command_exists("scp") {
        return Err(TransferError::Runtime("本机未找到 scp 命令".to_owned()));
    }
    let remote_spec = format!("{host}:{remote_path}");
    let mut argv = Vec::with_capacity(SSH_BATCH_OPTIONS.len() + 6);
    argv.push("scp".to_owned());
    argv.push("-p".to_owned());
    argv.extend(SSH_BATCH_OPTIONS.iter().map(|opt| (*opt).to_owned()));
    if recursive {
        argv.push("-r".to_owned());
    }
    argv.push("--".to_owned());
    match direction {
        TransferDirection::Push => {
            argv.push(local_path.to_owned());
            argv.push(remote_spec);
        }
        TransferDirection::Pull => {
            argv.push(remote_spec);
            argv.push(local_path.to_owned());
        }
    }
    Ok((argv, TransferMethod::Scp))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tempfile::tempdir;

    use super::*;

    type MockHandler =
        Box<dyn Fn(&[String], f64) -> Result<CommandOutput, TransferError> + Send + Sync>;

    /// 可记录调用历史并自定义返回结果的模拟子进程执行器。
    struct MockRunner {
        recorded: Mutex<Vec<Vec<String>>>,
        handler: MockHandler,
        existing_commands: Option<Vec<String>>,
    }

    impl MockRunner {
        fn new<F>(handler: F) -> Self
        where
            F: Fn(&[String], f64) -> Result<CommandOutput, TransferError> + Send + Sync + 'static,
        {
            Self {
                recorded: Mutex::new(Vec::new()),
                handler: Box::new(handler),
                existing_commands: None,
            }
        }

        fn with_existing_commands(mut self, commands: &[&str]) -> Self {
            self.existing_commands = Some(commands.iter().map(|cmd| (*cmd).to_owned()).collect());
            self
        }

        fn recorded(&self) -> Vec<Vec<String>> {
            self.recorded.lock().expect("锁不应中毒").clone()
        }
    }

    impl CommandRunner for MockRunner {
        fn run<'a>(
            &'a self,
            argv: &'a [String],
            timeout: f64,
        ) -> Pin<Box<dyn Future<Output = Result<CommandOutput, TransferError>> + Send + 'a>>
        {
            let args = argv.to_vec();
            Box::pin(async move {
                self.recorded.lock().expect("锁不应中毒").push(args.clone());
                (self.handler)(&args, timeout)
            })
        }

        fn command_exists(&self, program: &str) -> bool {
            match &self.existing_commands {
                Some(cmds) => cmds.iter().any(|cmd| cmd == program),
                None => true,
            }
        }
    }

    /// 规范化临时目录路径（避免 macOS `/var` 软链与 Windows `\\?\` 逐字前缀差异影响断言）。
    fn canonical_tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempdir().expect("创建临时目录失败");
        let root =
            strip_verbatim_prefix(std::fs::canonicalize(dir.path()).expect("规范化临时目录失败"));
        (dir, root)
    }

    /// 计算内存字节串的小写 SHA256 摘要，便于测试构造预期值。
    fn sha256_bytes(data: &[u8]) -> String {
        let digest = Sha256::digest(data);
        let mut hex = String::with_capacity(64);
        for byte in digest.iter() {
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    }

    #[test]
    fn test_validate_host_rejects_option_injection() {
        let err_dash = validate_host("-oProxyCommand=id").expect_err("应拒绝连字符开头");
        assert!(matches!(err_dash, TransferError::InvalidInput(_)));
        assert!(err_dash.to_string().contains("不能以 '-' 开头"));

        let err_empty = validate_host("   ").expect_err("应拒绝空主机名");
        assert!(matches!(err_empty, TransferError::InvalidInput(_)));
        assert!(err_empty.to_string().contains("不能为空"));

        let err_space = validate_host("host name").expect_err("应拒绝含空白主机名");
        assert!(matches!(err_space, TransferError::InvalidInput(_)));
        assert!(err_space.to_string().contains("非法空白"));

        let err_ctrl = validate_host("host\x07name").expect_err("应拒绝控制字符");
        assert!(matches!(err_ctrl, TransferError::InvalidInput(_)));
        assert!(err_ctrl.to_string().contains("控制字符"));

        assert!(matches!(
            validate_remote_path("   "),
            Err(TransferError::InvalidInput(_))
        ));
        assert!(matches!(
            validate_remote_path("/tmp/a\nb"),
            Err(TransferError::InvalidInput(_))
        ));
        assert!(matches!(
            validate_remote_path("/tmp/a\0b"),
            Err(TransferError::InvalidInput(_))
        ));
    }

    #[test]
    fn test_quote_remote_posix_path_handles_tilde() {
        assert_eq!(quote_remote_posix_path("~"), r#""$HOME""#);
        assert_eq!(
            quote_remote_posix_path("~/deploy/app.tar.gz"),
            r#""$HOME/"deploy/app.tar.gz"#
        );
        assert_eq!(
            quote_remote_posix_path("/tmp/my file.txt"),
            "'/tmp/my file.txt'"
        );
        assert_eq!(posix_quote(""), "''");
        assert_eq!(posix_quote("/tmp/it's.txt"), r"'/tmp/it'\''s.txt'");
    }

    #[tokio::test]
    async fn test_file_push_scp_with_sha256_verification() {
        let (_dir, tmp_path) = canonical_tempdir();
        let sample = tmp_path.join("patch.txt");
        let payload = b"hello remote server\n";
        std::fs::write(&sample, payload).expect("写入测试文件失败");
        let expected_sha = sha256_bytes(payload);
        let expected_sha_clone = expected_sha.clone();

        let runner = MockRunner::new(move |argv, _timeout| match argv[0].as_str() {
            "scp" => Ok(CommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            }),
            "ssh" => Ok(CommandOutput {
                exit_code: 0,
                stdout: expected_sha_clone.clone(),
                stderr: String::new(),
            }),
            other => panic!("未预期命令：{other}"),
        });

        let res = file_push_with_runner(
            FilePushOptions {
                host: "linux-host".to_owned(),
                local_path: sample.to_string_lossy().into_owned(),
                remote_path: "/tmp/patch.txt".to_owned(),
                recursive: false,
                use_rsync: false,
                verify_checksum: true,
                timeout: 120.0,
            },
            &runner,
        )
        .await
        .expect("上传应成功");

        assert_eq!(res.direction, TransferDirection::Push);
        assert_eq!(res.method, TransferMethod::Scp);
        assert_eq!(res.files_transferred, Some(1));
        assert_eq!(res.bytes_transferred, Some(payload.len() as u64));
        assert_eq!(res.sha256.as_deref(), Some(expected_sha.as_str()));
        assert_eq!(res.verified, Some(true));
        assert_eq!(res.verify_note, None);

        let recorded = runner.recorded();
        assert_eq!(recorded[0][0], "scp");
        assert!(recorded[0].iter().any(|arg| arg == "--"));
        assert_eq!(
            recorded[0].last().map(String::as_str),
            Some("linux-host:/tmp/patch.txt")
        );
    }

    #[tokio::test]
    async fn test_file_push_raises_on_checksum_mismatch() {
        let (_dir, tmp_path) = canonical_tempdir();
        let sample = tmp_path.join("data.bin");
        std::fs::write(&sample, b"abc").expect("写入测试文件失败");

        let runner = MockRunner::new(|argv, _timeout| {
            if argv[0] == "scp" {
                Ok(CommandOutput {
                    exit_code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            } else {
                Ok(CommandOutput {
                    exit_code: 0,
                    stdout: "0".repeat(64),
                    stderr: String::new(),
                })
            }
        });

        let err = file_push_with_runner(
            FilePushOptions {
                host: "linux-host".to_owned(),
                local_path: sample.to_string_lossy().into_owned(),
                remote_path: "/tmp/data.bin".to_owned(),
                recursive: false,
                use_rsync: false,
                verify_checksum: true,
                timeout: 120.0,
            },
            &runner,
        )
        .await
        .expect_err("SHA256 不一致应报错");

        assert!(matches!(err, TransferError::Runtime(_)));
        assert!(err.to_string().contains("SHA256 校验不一致"));
    }

    #[tokio::test]
    async fn test_file_push_directory_requires_recursive_and_supports_rsync() {
        let (_dir, tmp_path) = canonical_tempdir();
        let folder = tmp_path.join("dist");
        std::fs::create_dir(&folder).expect("创建目录失败");
        std::fs::write(folder.join("index.html"), "<h1>ok</h1>").expect("写入文件失败");

        let dummy_runner = MockRunner::new(|_, _| {
            Ok(CommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        });

        let err = file_push_with_runner(
            FilePushOptions {
                host: "linux-host".to_owned(),
                local_path: folder.to_string_lossy().into_owned(),
                remote_path: "/var/www/app/".to_owned(),
                recursive: false,
                use_rsync: false,
                verify_checksum: true,
                timeout: 120.0,
            },
            &dummy_runner,
        )
        .await
        .expect_err("上传目录未开 recursive 应报错");
        assert!(matches!(err, TransferError::InvalidInput(_)));
        assert!(err.to_string().contains("recursive=True"));

        let runner = MockRunner::new(|_argv, _timeout| {
            Ok(CommandOutput {
                exit_code: 0,
                stdout: "Number of files: 2".to_owned(),
                stderr: String::new(),
            })
        });

        let res = file_push_with_runner(
            FilePushOptions {
                host: "linux-host".to_owned(),
                local_path: format!("{}/", folder.display()),
                remote_path: "/var/www/app/".to_owned(),
                recursive: true,
                use_rsync: true,
                verify_checksum: true,
                timeout: 120.0,
            },
            &runner,
        )
        .await
        .expect("rsync 目录上传应成功");

        assert_eq!(res.method, TransferMethod::Rsync);
        assert_eq!(res.files_transferred, Some(1));
        assert_eq!(res.bytes_transferred, Some(b"<h1>ok</h1>".len() as u64));
        assert_eq!(res.verified, None);

        let recorded = runner.recorded();
        assert_eq!(recorded[0][0], "rsync");
        let local_arg = &recorded[0][recorded[0].len() - 2];
        assert!(local_arg.ends_with('/'));
    }

    #[tokio::test]
    async fn test_file_pull_falls_back_to_powershell_sha256() {
        let (_dir, tmp_path) = canonical_tempdir();
        let dst = tmp_path.join("win").join("app.log");
        let payload = b"windows log payload\n".to_vec();
        let expected_sha = sha256_bytes(&payload);

        let dst_clone = dst.clone();
        let payload_clone = payload.clone();
        let expected_upper = expected_sha.to_uppercase();

        let runner = MockRunner::new(move |argv, _timeout| {
            if argv[0] == "scp" {
                std::fs::write(&dst_clone, &payload_clone).expect("模拟写入下载文件失败");
                return Ok(CommandOutput {
                    exit_code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            if argv.iter().any(|arg| arg == "powershell") {
                return Ok(CommandOutput {
                    exit_code: 0,
                    stdout: expected_upper.clone(),
                    stderr: String::new(),
                });
            }
            Ok(CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "ParserError".to_owned(),
            })
        });

        let res = file_pull_with_runner(
            FilePullOptions {
                host: "win-host".to_owned(),
                remote_path: "C:/logs/app.log".to_owned(),
                local_path: dst.to_string_lossy().into_owned(),
                recursive: false,
                use_rsync: false,
                verify_checksum: true,
                timeout: 120.0,
            },
            &runner,
        )
        .await
        .expect("PowerShell 回退校验应成功");

        assert_eq!(res.verified, Some(true));
        assert_eq!(res.verify_note, None);
        assert_eq!(res.sha256.as_deref(), Some(expected_sha.as_str()));

        let recorded = runner.recorded();
        assert!(recorded.iter().any(|cmd| {
            cmd.iter().any(|arg| arg == "powershell")
                && cmd.iter().any(|arg| arg == "-EncodedCommand")
        }));
    }

    #[tokio::test]
    async fn test_file_pull_degrades_gracefully_when_remote_hash_unsupported() {
        let (_dir, tmp_path) = canonical_tempdir();
        let dst = tmp_path.join("nested").join("app.log");
        let dst_clone = dst.clone();

        let runner = MockRunner::new(move |argv, _timeout| {
            if argv[0] == "scp" {
                std::fs::write(&dst_clone, "downloaded log\n").expect("模拟写入下载文件失败");
                return Ok(CommandOutput {
                    exit_code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            Ok(CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "garbled \u{fffd} error".to_owned(),
            })
        });

        let res = file_pull_with_runner(
            FilePullOptions {
                host: "win-host".to_owned(),
                remote_path: "C:/logs/app.log".to_owned(),
                local_path: dst.to_string_lossy().into_owned(),
                recursive: false,
                use_rsync: false,
                verify_checksum: true,
                timeout: 120.0,
            },
            &runner,
        )
        .await
        .expect("远端不支持哈希时应降级成功");

        assert_eq!(res.direction, TransferDirection::Pull);
        assert_eq!(
            res.bytes_transferred,
            Some(b"downloaded log\n".len() as u64)
        );
        assert!(res.sha256.is_some());
        assert_eq!(res.verified, None);
        let note = res.verify_note.expect("应返回跳过说明");
        assert!(note.contains("跳过哈希校验"));
        assert!(!note.contains('\u{fffd}'));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_remote_sha256_handles_spaces_and_unicode_filename() {
        let (_dir, tmp_path) = canonical_tempdir();
        let target_dir = tmp_path.join("目标 目录");
        std::fs::create_dir(&target_dir).expect("创建含空格中文目录失败");
        let filename = "测试 文件 (1).pdf";
        let payload = b"pdf binary payload\n";
        std::fs::write(target_dir.join(filename), payload).expect("写入含空格中文文件失败");
        let expected_sha = sha256_bytes(payload);

        let captured_cmd: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured_cmd);

        let runner = MockRunner::new(move |argv, _timeout| {
            assert_eq!(argv[0], "ssh");
            let remote_cmd = argv.last().expect("ssh 命令应包含远端脚本").clone();
            captured_clone
                .lock()
                .expect("锁不应中毒")
                .push(remote_cmd.clone());
            let output = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(&remote_cmd)
                .output()
                .expect("本机 /bin/sh 执行失败");
            Ok(CommandOutput {
                exit_code: exit_status_code(output.status),
                stdout: String::from_utf8_lossy(&output.stdout).trim().to_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            })
        });

        let (actual_sha, note) = remote_sha256(
            "linux-host",
            &target_dir.to_string_lossy(),
            filename,
            10.0,
            &runner,
        )
        .await
        .expect("远端 SHA256 查询应成功");

        assert_eq!(note, None);
        assert_eq!(actual_sha.as_deref(), Some(expected_sha.as_str()));

        let cmds = captured_cmd.lock().expect("锁不应中毒");
        assert!(!cmds.is_empty());
        assert!(!cmds[0].contains("file_digest"));
        assert!(cmds[0].contains(r#"p="$p/""#));
    }

    #[tokio::test]
    async fn test_file_pull_windows_backslash_path_into_local_dir() {
        let (_dir, tmp_path) = canonical_tempdir();
        let dst_dir = tmp_path.join("downloads");
        std::fs::create_dir(&dst_dir).expect("创建下载目录失败");
        let payload = b"win backslash log\n".to_vec();
        let expected_sha = sha256_bytes(&payload);

        let dst_dir_clone = dst_dir.clone();
        let payload_clone = payload.clone();
        let expected_sha_clone = expected_sha.clone();

        let runner = MockRunner::new(move |argv, _timeout| {
            if argv[0] == "scp" {
                std::fs::write(dst_dir_clone.join("report 1.log"), &payload_clone)
                    .expect("模拟写入下载文件失败");
                return Ok(CommandOutput {
                    exit_code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            if argv.iter().any(|arg| arg == "powershell") {
                return Ok(CommandOutput {
                    exit_code: 0,
                    stdout: expected_sha_clone.clone(),
                    stderr: String::new(),
                });
            }
            Ok(CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "not posix".to_owned(),
            })
        });

        let res = file_pull_with_runner(
            FilePullOptions {
                host: "win-host".to_owned(),
                remote_path: r"C:\Users\demo\logs\report 1.log".to_owned(),
                local_path: dst_dir.to_string_lossy().into_owned(),
                recursive: false,
                use_rsync: false,
                verify_checksum: true,
                timeout: 120.0,
            },
            &runner,
        )
        .await
        .expect("Windows 反斜杠路径下载应成功");

        assert_eq!(res.verified, Some(true));
        assert_eq!(res.bytes_transferred, Some(payload.len() as u64));
        assert_eq!(res.sha256.as_deref(), Some(expected_sha.as_str()));
        assert_eq!(
            res.local_path,
            dst_dir.join("report 1.log").to_string_lossy()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_subprocess_forces_rsync_old_args_semantics() {
        let runner = SystemCommandRunner;
        let argv = vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            r#"printf %s "$RSYNC_OLD_ARGS""#.to_owned(),
        ];
        let output = runner
            .run(&argv, 5.0)
            .await
            .expect("SystemCommandRunner 执行应成功");
        assert_eq!(output.exit_code, 0);
        assert_eq!(output.stdout, "1");
    }

    #[test]
    fn test_quote_rsync_remote_path_preserves_tilde_and_quotes_spaces() {
        assert_eq!(quote_rsync_remote_path("/var/www/app/"), "/var/www/app/");
        assert_eq!(quote_rsync_remote_path("~/deploy/app/"), "~/deploy/app/");
        assert_eq!(
            quote_rsync_remote_path("/tmp/my app/a (1).txt"),
            "'/tmp/my app/a (1).txt'"
        );
        assert_eq!(quote_rsync_remote_path("~/my app/"), "~/'my app/'");
        assert_eq!(quote_rsync_remote_path("~"), "~");
    }

    #[tokio::test]
    async fn test_file_pull_failure_reports_exit_code_stderr_and_cleans_created_empty_dirs() {
        let (_dir, tmp_path) = canonical_tempdir();
        let existing_root = tmp_path.join("existing");
        std::fs::create_dir(&existing_root).expect("创建已有目录失败");
        let target_file = existing_root
            .join("new_a")
            .join("new_b")
            .join("missing.txt");

        let failing_scp = MockRunner::new(|_argv, _timeout| {
            Ok(CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "scp: C:/missing.txt: No such file or directory".to_owned(),
            })
        });

        let err = file_pull_with_runner(
            FilePullOptions {
                host: "win-host".to_owned(),
                remote_path: "C:/missing.txt".to_owned(),
                local_path: target_file.to_string_lossy().into_owned(),
                recursive: false,
                use_rsync: false,
                verify_checksum: true,
                timeout: 120.0,
            },
            &failing_scp,
        )
        .await
        .expect_err("拉取不存在文件应报错");

        let msg = err.to_string();
        assert!(msg.contains("退出码 1"));
        assert!(msg.contains("No such file or directory"));
        assert!(existing_root.exists());
        assert!(!existing_root.join("new_a").exists());

        // 递归拉取失败且 scp 半途建出空子目录时，也应连同新建外层目录一并清理。
        let recursive_dst = existing_root.join("pull_failed");
        let recursive_dst_clone = recursive_dst.clone();
        let failing_recursive_scp = MockRunner::new(move |_argv, _timeout| {
            std::fs::create_dir_all(recursive_dst_clone.join("agent"))
                .expect("模拟创建半途空子目录失败");
            Ok(CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "scp: symlink permission denied".to_owned(),
            })
        });

        let err2 = file_pull_with_runner(
            FilePullOptions {
                host: "win-host".to_owned(),
                remote_path: "C:/Users/demo/.config/agent".to_owned(),
                local_path: format!("{}/", recursive_dst.display()),
                recursive: true,
                use_rsync: false,
                verify_checksum: true,
                timeout: 120.0,
            },
            &failing_recursive_scp,
        )
        .await
        .expect_err("递归拉取失败应报错");

        assert!(err2.to_string().contains("symlink permission denied"));
        assert!(existing_root.exists());
        assert!(!recursive_dst.exists());

        // 若半途已写入文件，则绝不删除非空目录树。
        let nonempty_dst = existing_root.join("pull_partial");
        let nonempty_dst_clone = nonempty_dst.clone();
        let partial_scp = MockRunner::new(move |_argv, _timeout| {
            let sub = nonempty_dst_clone.join("agent");
            std::fs::create_dir_all(&sub).expect("创建半途目录失败");
            std::fs::write(sub.join("partial.bin"), b"data").expect("写入半途文件失败");
            Ok(CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "scp: interrupted".to_owned(),
            })
        });

        let _ = file_pull_with_runner(
            FilePullOptions {
                host: "win-host".to_owned(),
                remote_path: "C:/Users/demo/.config/agent".to_owned(),
                local_path: format!("{}/", nonempty_dst.display()),
                recursive: true,
                use_rsync: false,
                verify_checksum: true,
                timeout: 120.0,
            },
            &partial_scp,
        )
        .await
        .expect_err("半途中断应报错");
        assert!(nonempty_dst.join("agent").join("partial.bin").exists());
    }

    #[tokio::test]
    async fn test_file_pull_recursive_reports_actual_dir_path_and_statistics() {
        let (_dir, tmp_path) = canonical_tempdir();

        // 场景 1：scp + 尾斜杠目录（预先建好外层目录 -> 嵌套落盘至 extensions 子目录）。
        let nested_outer = tmp_path.join("pull_nested");
        let nested_outer_clone = nested_outer.clone();
        let fake_scp_nested = MockRunner::new(move |_argv, _timeout| {
            let inner = nested_outer_clone.join("extensions");
            std::fs::create_dir_all(inner.join("sub")).expect("创建嵌套子目录失败");
            std::fs::write(inner.join("a.ts"), b"12345").expect("写入 a.ts 失败");
            std::fs::write(inner.join("sub").join("b.ts"), b"1234567890").expect("写入 b.ts 失败");
            Ok(CommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        });

        let res_nested = file_pull_with_runner(
            FilePullOptions {
                host: "win-host".to_owned(),
                remote_path: "D:/Work/app/extensions".to_owned(),
                local_path: format!("{}/", nested_outer.display()),
                recursive: true,
                use_rsync: false,
                verify_checksum: true,
                timeout: 120.0,
            },
            &fake_scp_nested,
        )
        .await
        .expect("scp 嵌套目录下载应成功");

        assert_eq!(
            res_nested.local_path,
            nested_outer.join("extensions").to_string_lossy()
        );
        assert_eq!(res_nested.files_transferred, Some(2));
        assert_eq!(res_nested.bytes_transferred, Some(15));

        // 场景 2：scp + 不存在且无尾斜杠目标（直接落盘为目标目录，不嵌套同名子目录）。
        let direct_dst = tmp_path.join("pull_direct");
        let direct_dst_clone = direct_dst.clone();
        let fake_scp_direct = MockRunner::new(move |_argv, _timeout| {
            std::fs::create_dir_all(&direct_dst_clone).expect("创建直落目录失败");
            std::fs::write(direct_dst_clone.join("a.ts"), b"abcdef").expect("写入 a.ts 失败");
            Ok(CommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        });

        let res_direct = file_pull_with_runner(
            FilePullOptions {
                host: "win-host".to_owned(),
                remote_path: "D:/Work/app/extensions".to_owned(),
                local_path: direct_dst.to_string_lossy().into_owned(),
                recursive: true,
                use_rsync: false,
                verify_checksum: true,
                timeout: 120.0,
            },
            &fake_scp_direct,
        )
        .await
        .expect("scp 直落目录下载应成功");

        assert_eq!(res_direct.local_path, direct_dst.to_string_lossy());
        assert_eq!(res_direct.files_transferred, Some(1));
        assert_eq!(res_direct.bytes_transferred, Some(6));

        // 场景 3：rsync 远端带尾斜杠平铺，不带尾斜杠嵌套。
        let rsync_flat = tmp_path.join("rsync_flat");
        let rsync_flat_clone = rsync_flat.clone();
        let fake_rsync_flat = MockRunner::new(move |_argv, _timeout| {
            std::fs::create_dir_all(&rsync_flat_clone).expect("创建 rsync 平铺目录失败");
            std::fs::write(rsync_flat_clone.join("index.html"), b"hello")
                .expect("写入 index.html 失败");
            Ok(CommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        });

        let res_flat = file_pull_with_runner(
            FilePullOptions {
                host: "linux-host".to_owned(),
                remote_path: "/var/www/app/".to_owned(),
                local_path: format!("{}/", rsync_flat.display()),
                recursive: true,
                use_rsync: true,
                verify_checksum: true,
                timeout: 120.0,
            },
            &fake_rsync_flat,
        )
        .await
        .expect("rsync 平铺目录下载应成功");

        assert_eq!(res_flat.local_path, rsync_flat.to_string_lossy());
        assert_eq!(res_flat.files_transferred, Some(1));
        assert_eq!(res_flat.bytes_transferred, Some(5));

        let rsync_nested = tmp_path.join("rsync_nested");
        let rsync_nested_clone = rsync_nested.clone();
        let fake_rsync_nested = MockRunner::new(move |_argv, _timeout| {
            let app_dir = rsync_nested_clone.join("app");
            std::fs::create_dir_all(&app_dir).expect("创建 rsync 嵌套目录失败");
            std::fs::write(app_dir.join("index.html"), b"world").expect("写入 index.html 失败");
            Ok(CommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        });

        let res_rsync_nested = file_pull_with_runner(
            FilePullOptions {
                host: "linux-host".to_owned(),
                remote_path: "/var/www/app".to_owned(),
                local_path: format!("{}/", rsync_nested.display()),
                recursive: true,
                use_rsync: true,
                verify_checksum: true,
                timeout: 120.0,
            },
            &fake_rsync_nested,
        )
        .await
        .expect("rsync 嵌套目录下载应成功");

        assert_eq!(
            res_rsync_nested.local_path,
            rsync_nested.join("app").to_string_lossy()
        );
        assert_eq!(res_rsync_nested.files_transferred, Some(1));
        assert_eq!(res_rsync_nested.bytes_transferred, Some(5));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_system_command_runner_timeout_kills_process() {
        let runner = SystemCommandRunner;
        let argv = vec!["/bin/sh".to_owned(), "-c".to_owned(), "sleep 10".to_owned()];
        let err = runner
            .run(&argv, 1.0)
            .await
            .expect_err("超时子进程应返回 Timeout 错误");
        assert!(matches!(err, TransferError::Timeout(_)));
        assert!(err.to_string().contains("命令执行超时"));
    }

    #[test]
    fn test_resolve_local_path_expands_tilde_and_normalizes_missing_path() {
        let home = dirs::home_dir().expect("应能获取当前用户主目录");
        let expected_home = std::fs::canonicalize(&home)
            .map(strip_verbatim_prefix)
            .unwrap_or(home);
        let resolved_tilde = resolve_local_path("~").expect("应成功展开 ~");
        assert_eq!(resolved_tilde, expected_home);

        let resolved_sub = resolve_local_path("~/nonexistent_a/sub/../b.txt")
            .expect("目标不存在时也应返回规范绝对路径");
        assert_eq!(
            resolved_sub,
            expected_home.join("nonexistent_a").join("b.txt")
        );
    }

    #[test]
    fn test_build_powershell_sha256_args_encodes_utf16le_script() {
        let args = build_powershell_sha256_args(r"~\my dir\it's.log", "file'1.log");
        assert_eq!(args[0], "powershell");
        assert_eq!(args[1], "-NoProfile");
        assert_eq!(args[2], "-NonInteractive");
        assert_eq!(args[3], "-EncodedCommand");

        let raw_bytes = BASE64_STANDARD.decode(&args[4]).expect("Base64 解码应成功");
        let (pairs, remainder) = raw_bytes.as_chunks::<2>();
        assert!(remainder.is_empty());
        let units: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
        let script = String::from_utf16(&units).expect("UTF-16LE 解码应成功");
        assert!(script.contains(r"$p = Join-Path $HOME 'my dir\it''s.log'"));
        assert!(script.contains("$p = Join-Path $p 'file''1.log'"));
        assert!(script.contains("Get-FileHash -Algorithm SHA256 -LiteralPath $p"));
    }

    #[tokio::test]
    async fn test_missing_local_command_and_verify_timeout_cap() {
        let (_dir, tmp_path) = canonical_tempdir();
        let sample = tmp_path.join("a.txt");
        std::fs::write(&sample, b"hi").expect("写入测试文件失败");

        let no_rsync = MockRunner::new(|_, _| unreachable!("缺命令时不应调用子进程"))
            .with_existing_commands(&["scp"]);
        let err_rsync = file_push_with_runner(
            FilePushOptions {
                host: "linux-host".to_owned(),
                local_path: sample.to_string_lossy().into_owned(),
                remote_path: "/tmp/a.txt".to_owned(),
                recursive: false,
                use_rsync: true,
                verify_checksum: false,
                timeout: 60.0,
            },
            &no_rsync,
        )
        .await
        .expect_err("缺少 rsync 时应报错");
        assert!(err_rsync.to_string().contains("本机未找到 rsync 命令"));

        let seen_timeouts: Arc<Mutex<Vec<(String, f64)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen_timeouts);
        let expected_sha = sha256_bytes(b"hi");
        let runner = MockRunner::new(move |argv, timeout| {
            seen_clone
                .lock()
                .expect("锁不应中毒")
                .push((argv[0].clone(), timeout));
            if argv[0] == "scp" {
                Ok(CommandOutput {
                    exit_code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            } else {
                Ok(CommandOutput {
                    exit_code: 0,
                    stdout: expected_sha.clone(),
                    stderr: String::new(),
                })
            }
        });

        let _ = file_push_with_runner(
            FilePushOptions {
                host: "linux-host".to_owned(),
                local_path: sample.to_string_lossy().into_owned(),
                remote_path: "/tmp/a.txt".to_owned(),
                recursive: false,
                use_rsync: false,
                verify_checksum: true,
                timeout: 120.0,
            },
            &runner,
        )
        .await
        .expect("上传并校验应成功");

        let recorded_timeouts = seen_timeouts.lock().expect("锁不应中毒");
        assert_eq!(recorded_timeouts[0], ("scp".to_owned(), 120.0));
        assert_eq!(recorded_timeouts[1], ("ssh".to_owned(), 30.0));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_cleanup_skips_symlinks_and_measure_directory_does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;

        let (_dir, tmp_path) = canonical_tempdir();
        let outside = tmp_path.join("outside");
        std::fs::create_dir(&outside).expect("创建外部目录失败");
        std::fs::write(outside.join("secret.txt"), b"1234567890").expect("写入外部文件失败");

        // cleanup_empty_dirs 发现符号链接时应立即放弃清理，不触碰外层或链接目标。
        let pull_with_link = tmp_path.join("pull_with_link");
        let pull_clone = pull_with_link.clone();
        let outside_clone = outside.clone();
        let runner = MockRunner::new(move |_argv, _timeout| {
            symlink(&outside_clone, pull_clone.join("link_dir")).expect("创建目录符号链接失败");
            Err(TransferError::Timeout(
                "命令执行超时（>5s）：scp".to_owned(),
            ))
        });
        let _ = file_pull_with_runner(
            FilePullOptions {
                host: "linux-host".to_owned(),
                remote_path: "/remote/dir".to_owned(),
                local_path: format!("{}/", pull_with_link.display()),
                recursive: true,
                use_rsync: false,
                verify_checksum: false,
                timeout: 5.0,
            },
            &runner,
        )
        .await
        .expect_err("超时应返回错误");
        assert!(pull_with_link.exists());
        assert!(outside.join("secret.txt").exists());

        // measure_directory_sync 遇到目录符号链接（含循环链接）时不跟随统计。
        let measured = tmp_path.join("measured");
        std::fs::create_dir(&measured).expect("创建统计目录失败");
        std::fs::write(measured.join("real.txt"), b"hello").expect("写入普通文件失败");
        symlink(&outside, measured.join("outside_link")).expect("创建外部目录链接失败");
        symlink(&measured, measured.join("self_loop")).expect("创建循环目录链接失败");

        let (files, bytes) = measure_directory_sync(&measured);
        assert_eq!(files, 1);
        assert_eq!(bytes, 5);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_system_command_runner_handles_large_concurrent_stdout_and_stderr_without_deadlock()
     {
        let runner = SystemCommandRunner;
        // 同时向 stdout 与 stderr 各写入 300KB（均超过常见 64KB 管道缓冲上限），验证并发排空不死锁。
        let script = "(dd if=/dev/zero bs=1024 count=300 2>/dev/null | tr '\\0' 'E' >&2) & \
                      (dd if=/dev/zero bs=1024 count=300 2>/dev/null | tr '\\0' 'O') & \
                      wait";
        let argv = vec!["/bin/sh".to_owned(), "-c".to_owned(), script.to_owned()];
        let output = runner
            .run(&argv, 10.0)
            .await
            .expect("大输出子进程不应发生管道死锁或超时");

        let expected_bytes = 300 * 1024;
        assert_eq!(output.exit_code, 0);
        assert_eq!(output.stdout.len(), expected_bytes);
        assert_eq!(output.stderr.len(), expected_bytes);
        assert!(output.stdout.bytes().all(|b| b == b'O'));
        assert!(output.stderr.bytes().all(|b| b == b'E'));
    }

    #[tokio::test]
    async fn test_file_pull_raises_on_checksum_mismatch() {
        let (_dir, tmp_path) = canonical_tempdir();
        let dst = tmp_path.join("pulled.bin");
        let dst_clone = dst.clone();

        let runner = MockRunner::new(move |argv, _timeout| {
            if argv[0] == "scp" {
                std::fs::write(&dst_clone, b"downloaded payload\n").expect("模拟写入下载文件失败");
                Ok(CommandOutput {
                    exit_code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            } else {
                Ok(CommandOutput {
                    exit_code: 0,
                    stdout: "f".repeat(64),
                    stderr: String::new(),
                })
            }
        });

        let err = file_pull_with_runner(
            FilePullOptions {
                host: "linux-host".to_owned(),
                remote_path: "/tmp/pulled.bin".to_owned(),
                local_path: dst.to_string_lossy().into_owned(),
                recursive: false,
                use_rsync: false,
                verify_checksum: true,
                timeout: 120.0,
            },
            &runner,
        )
        .await
        .expect_err("下载后 SHA256 不一致应报错");

        assert!(matches!(err, TransferError::Runtime(_)));
        assert!(err.to_string().contains("下载后 SHA256 校验不一致"));
    }

    #[tokio::test]
    async fn test_remote_sha256_handles_missing_and_unsupported_branches() {
        // 分支 1：POSIX 返回 __MISSING__ 时直接提示未找到，不回退 PowerShell。
        let missing_posix = MockRunner::new(|_argv, _timeout| {
            Ok(CommandOutput {
                exit_code: 2,
                stdout: "__MISSING__".to_owned(),
                stderr: String::new(),
            })
        });
        let (sha, note) = remote_sha256(
            "linux-host",
            "/tmp/missing.txt",
            "missing.txt",
            10.0,
            &missing_posix,
        )
        .await
        .expect("__MISSING__ 分支不应抛错");
        assert_eq!(sha, None);
        assert_eq!(
            note.as_deref(),
            Some("远端未找到待校验文件：/tmp/missing.txt")
        );
        assert_eq!(missing_posix.recorded().len(), 1);

        // 分支 2：POSIX 返回 __UNSUPPORTED__ 时直接提示跳过哈希校验，不回退 PowerShell。
        let unsupported_posix = MockRunner::new(|_argv, _timeout| {
            Ok(CommandOutput {
                exit_code: 0,
                stdout: "__UNSUPPORTED__".to_owned(),
                stderr: String::new(),
            })
        });
        let (sha, note) = remote_sha256(
            "linux-host",
            "/tmp/a.txt",
            "a.txt",
            10.0,
            &unsupported_posix,
        )
        .await
        .expect("__UNSUPPORTED__ 分支不应抛错");
        assert_eq!(sha, None);
        assert_eq!(
            note.as_deref(),
            Some("远端缺少 sha256sum / shasum / python3，已跳过哈希校验")
        );
        assert_eq!(unsupported_posix.recorded().len(), 1);

        // 分支 3：POSIX 失败后回退 PowerShell 返回 __MISSING__，也应给出未找到提示。
        let missing_ps = MockRunner::new(|argv, _timeout| {
            if argv.iter().any(|arg| arg == "powershell") {
                Ok(CommandOutput {
                    exit_code: 2,
                    stdout: "__MISSING__".to_owned(),
                    stderr: String::new(),
                })
            } else {
                Ok(CommandOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: "ParserError".to_owned(),
                })
            }
        });
        let (sha, note) = remote_sha256(
            "win-host",
            "C:/logs/missing.log",
            "missing.log",
            10.0,
            &missing_ps,
        )
        .await
        .expect("PowerShell __MISSING__ 分支不应抛错");
        assert_eq!(sha, None);
        assert_eq!(
            note.as_deref(),
            Some("远端未找到待校验文件：C:/logs/missing.log")
        );
        assert_eq!(missing_ps.recorded().len(), 2);
    }

    /// `~//...` 含重复斜杠时不得丢弃主目录前缀而落入绝对路径。
    #[test]
    fn test_expand_tilde_strips_duplicate_slashes_and_keeps_home() {
        let home = dirs::home_dir().expect("应能获取用户主目录");
        assert_eq!(expand_tilde("~").expect("展开 ~ 失败"), home);
        assert_eq!(expand_tilde("~/").expect("展开 ~/ 失败"), home);
        assert_eq!(expand_tilde("~//").expect("展开 ~// 失败"), home);
        assert_eq!(
            expand_tilde("~//private/tmp/file.txt").expect("展开 ~// 失败"),
            home.join("private/tmp/file.txt")
        );
        assert_eq!(
            expand_tilde("~///a/b.log").expect("展开 ~/// 失败"),
            home.join("a/b.log")
        );
    }

    /// 传输命令超时强杀时应同步回收同一进程组内的后代进程，不残留孤儿进程。
    #[cfg(unix)]
    #[tokio::test]
    async fn test_system_command_runner_timeout_kills_descendant_process_group() {
        let dir = tempdir().expect("创建临时目录失败");
        let pid_file = dir.path().join("child.pid");
        let script = format!(
            "sleep 60 & echo $! > {}; wait",
            posix_quote(&pid_file.to_string_lossy())
        );
        let argv = vec!["/bin/sh".to_owned(), "-c".to_owned(), script];

        let err = SystemCommandRunner
            .run(&argv, 1.0)
            .await
            .expect_err("超长子进程树应超时报错");
        assert!(matches!(err, TransferError::Timeout(_)));

        let text = std::fs::read_to_string(&pid_file).expect("应已写入后代 sleep PID");
        let child_pid: libc::pid_t = text.trim().parse().expect("解析后代 PID 失败");
        assert!(child_pid > 0);

        let mut gone = false;
        for _ in 0..20 {
            // SAFETY: kill(pid, 0) 仅检测进程是否存活。
            let rc = unsafe { libc::kill(child_pid, 0) };
            if rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if !gone {
            unsafe {
                let _ = libc::kill(child_pid, libc::SIGKILL);
            }
        }
        assert!(gone, "传输超时后仍残留后代进程 PID {child_pid}");
    }
}
