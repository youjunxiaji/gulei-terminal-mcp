//! gulei-terminal-mcp CLI 入口：解析参数并启动 stdio MCP 服务。

use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use gulei_terminal_mcp::server::TerminalServer;
use rmcp::ServiceExt;
use rmcp::transport::stdio;

/// 命令行参数定义。
#[derive(Debug, Parser)]
#[command(
    name = "gulei-terminal-mcp",
    version,
    about = "轻量级事件驱动持久终端与文件传输 MCP 服务（默认通过 stdio 运行）"
)]
struct Cli {}

/// 等待进程级终止信号（Ctrl-C 或 Unix SIGTERM），用于优雅退出前触发会话清理。
async fn wait_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut stream) = sigterm {
                    let _ = stream.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn run_stdio_server(server: TerminalServer) -> Result<(), String> {
    let running = server
        .serve(stdio())
        .await
        .map_err(|err| format!("MCP 初始化或 stdio 传输异常：{err}"))?;
    let cancel_token = running.cancellation_token();
    let mut wait_task = tokio::spawn(async move { running.waiting().await });

    tokio::select! {
        res = &mut wait_task => {
            match res {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(err)) => Err(format!("MCP 服务主循环异常退出：{err}")),
                Err(err) => Err(format!("MCP 服务协程异常终止：{err}")),
            }
        }
        _ = wait_shutdown_signal() => {
            cancel_token.cancel();
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut wait_task).await;
            Ok(())
        }
    }
}

fn main() -> ExitCode {
    let _cli = Cli::parse();

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("gulei-terminal-mcp 创建 Tokio 运行时失败：{err}");
            return ExitCode::FAILURE;
        }
    };

    let exit_code = runtime.block_on(async {
        let server = TerminalServer::new();
        let cleanup_server = server.clone();

        let code = match run_stdio_server(server).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("gulei-terminal-mcp 运行失败：{err}");
                ExitCode::FAILURE
            }
        };

        // 服务退出前强制回收全部活跃 PTY 会话与子进程组。
        let _ = cleanup_server.close_all().await;
        code
    });

    // rmcp stdio 底层依赖 Tokio blocking 线程同步读取 stdin，不可取消；
    // 必须使用 shutdown_timeout 避免收到 SIGTERM 且宿主尚未关闭 stdin 时永久阻塞在 Runtime::drop。
    runtime.shutdown_timeout(Duration::from_millis(200));
    exit_code
}
