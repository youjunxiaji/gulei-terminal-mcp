# gulei-terminal-mcp

[![CI](https://github.com/youjunxiaji/gulei-terminal-mcp/actions/workflows/ci.yml/badge.svg)](https://github.com/youjunxiaji/gulei-terminal-mcp/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/youjunxiaji/gulei-terminal-mcp)](https://github.com/youjunxiaji/gulei-terminal-mcp/releases)
[![PyPI](https://img.shields.io/pypi/v/gulei-terminal-mcp)](https://pypi.org/project/gulei-terminal-mcp/)
[![npm](https://img.shields.io/npm/v/gulei-terminal-mcp)](https://www.npmjs.com/package/gulei-terminal-mcp)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

基于 Rust、`rmcp`、`portable-pty` 与 `tokio` 实现的轻量级事件驱动持久终端与受控文件传输 MCP 服务。

## 核心特性

- **单一原生二进制与低开销运行**：编译为独立可执行文件，无外部解释器或虚拟环境依赖，毫秒级冷启动，常驻内存约 6 MB，支持 `SIGINT` / `SIGTERM` 优雅回收全部子进程组。
- **事件驱动持久 PTY**：独立读线程配合 Tokio `Notify` 唤醒驱动终端读写，原生支持 Unix PTY 与 Windows ConPTY，避免盲轮询。
- **结构化执行（`session_run`）**：自动包裹防回显闭合双哨兵，剥离命令回显与终端提示符，直接返回 `{output, exit_code, timed_out}`，兼容 POSIX Shell 与 PowerShell（PowerShell 首次执行自动关闭 PSReadLine 历史写入与预测联想，对未就绪或已结束会话做前置拦截，并支持 Windows 无符号 32 位退出码与 Unix 负信号退出码）。
- **输出清洗与增量解码**：使用状态机增量 UTF-8 解码避免跨块中文乱码；剥离 ANSI/OSC 控制序列的同时结合终端行列与 VT100 `xenl` 延迟自动折行追踪，将 ConPTY 垂直光标定位还原为真实换行，并折叠 `\r` 同行进度条帧。
- **精确读指针交互（`session_interact`）**：基于原子快照游标支持 `sudo` 密码、交互式确认、REPL、`control_char`（`c`/`d`/`z`/`l`）及空输入续读，高吞吐并发流下不丢字节、不提前吞尾报 EOF。
- **受控文件传输（`file_push` / `file_pull`）**：直接复用本机 `~/.ssh/config` 走 `scp` 或 `rsync`，单文件传输内置 Linux/macOS 与 Windows PowerShell 两端 SHA256 校验，目录传输返回实际落盘路径、文件数与总字节数，失败时透传退出码与 `stderr` 并自动清理本次新建的空目录。
- **进程组级清理**：关闭会话时对空闲就绪的 POSIX（`Ctrl-D`）与 PowerShell（`exit`）会话先做优雅退出，超时或服务退出时先杀进程组并回收子进程再释放 PTY 句柄。

## 暴露工具（7 个）

| 工具 | 用途 |
|---|---|
| `session_open` | 启动持久 PTY 会话并可选等待提示符或输出就绪（默认 180×48 宽行） |
| `session_run` | 在持久会话中结构化执行命令，返回清洗后输出与真实退出码 |
| `session_interact` | 发送交互输入并按正则或静默窗口等待，支持空输入纯读取 |
| `session_list` | 查看全部活跃或已退出的持久会话状态 |
| `session_close` | 关闭单个或全部会话并彻底清理子进程组 |
| `file_push` | 复用 `~/.ssh/config` 上传本地文件或目录到远程主机（支持 SHA256 校验） |
| `file_pull` | 复用 `~/.ssh/config` 从远程主机下载文件或目录到本地（支持 SHA256 校验） |

## 安装与配置

### 方式一：通过 `uvx` 一键运行（推荐）

发布到 PyPI 的预编译 Wheel 内置各平台原生 Rust 二进制，无需本地编译或 Python 运行时代码，直接通过 `uvx` 启动：

```json
{
    "mcpServers": {
        "gulei-terminal": {
            "command": "uvx",
            "args": ["gulei-terminal-mcp"]
        }
    }
}
```

也可以用 `uv tool install gulei-terminal-mcp` 安装为全局命令，随后在 MCP 配置中将 `"command"` 设为 `"gulei-terminal-mcp"`、`"args"` 设为 `[]`。

### 方式二：通过 `npx` 一键运行（Node.js ≥ 18）

首次运行自动从 GitHub Releases 下载对应平台的原生 Rust 二进制并校验 `SHA256SUMS.txt`，缓存到本地后直接拉起：

```json
{
    "mcpServers": {
        "gulei-terminal": {
            "command": "npx",
            "args": ["-y", "gulei-terminal-mcp"]
        }
    }
}
```

> 如需自定义下载镜像或缓存目录，可通过环境变量 `GULEI_TERMINAL_DOWNLOAD_BASE_URL` 与 `GULEI_TERMINAL_CACHE_DIR` 覆盖。

### 方式三：下载 GitHub Releases 预编译二进制

前往 [Releases](https://github.com/youjunxiaji/gulei-terminal-mcp/releases) 下载对应平台压缩包（提供 macOS ARM64/Intel、Linux x64/ARM64 glibc 与 musl、Windows x64/ARM64 及 `SHA256SUMS.txt`），解压后将可执行文件放入 `PATH` 或在 MCP 配置中填写绝对路径：

```json
{
    "mcpServers": {
        "gulei-terminal": {
            "command": "/path/to/gulei-terminal-mcp",
            "args": []
        }
    }
}
```

> macOS 首次运行从浏览器下载的未公证二进制时，如遇 Gatekeeper 提示，可执行 `xattr -dr com.apple.quarantine /path/to/gulei-terminal-mcp`。

### 方式四：使用 Cargo 从源码安装

```bash
cargo install --git https://github.com/youjunxiaji/gulei-terminal-mcp --locked
```

## 本地开发与验证

```bash
# 本地全量校验
cargo fmt --check
cargo check --all-targets --locked
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked

# 构建 Release 二进制（产物位于 target/release/gulei-terminal-mcp）
cargo build --release --locked
```

## 发版流程

1. 同步更新 `Cargo.toml` 与 `npm/package.json` 中的 `version` 并提交到 `main`。
2. 推送匹配的语义化标签（如 `v0.1.0`），GitHub Actions 会自动构建全平台二进制归档与 PyPI Wheel，生成 `SHA256SUMS.txt`，创建 GitHub Release，并通过 OIDC Trusted Publishing 发布至 PyPI 与 npm。

## 许可证

本项目基于 [MIT License](LICENSE) 开源。
