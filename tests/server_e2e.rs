//! 基于官方 rmcp 内存双工流 Client 的端到端服务端与协议集成测试。

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::process::Command;
use std::sync::Arc;

use gulei_terminal_mcp::pty_session::SessionManager;
use gulei_terminal_mcp::server::TerminalServer;
use gulei_terminal_mcp::transfer::{CommandOutput, CommandRunner, TransferError};
use rmcp::model::{CallToolRequestParams, CallToolResult, Tool};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::TokioChildProcess;
use rmcp::{ServiceExt, object};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// 通过内存双工流同时启动 `TerminalServer` 与 `rmcp` 客户端。
async fn connect_memory_client(
    server: TerminalServer,
) -> (RunningService<RoleClient, ()>, tokio::task::JoinHandle<()>) {
    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let cleanup_server = server.clone();
    let server_handle = tokio::spawn(async move {
        let running = server
            .serve(server_stream)
            .await
            .expect("内存 MCP 服务端初始化失败");
        let _ = running.waiting().await;
        let _ = cleanup_server.close_all().await;
    });
    let client = ().serve(client_stream).await.expect("内存 MCP 客户端连接失败");
    (client, server_handle)
}

/// 关闭客户端并等待内存服务端协程彻底退出。
async fn shutdown_memory_pair(
    client: RunningService<RoleClient, ()>,
    server_handle: tokio::task::JoinHandle<()>,
) {
    let _ = client.cancel().await;
    server_handle.await.expect("内存 MCP 服务端协程异常结束");
}

/// 提取工具响应中全部文本块并按换行拼接。
fn join_text_blocks(result: &CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| block.as_text().map(|text| text.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 断言工具注解字段与 Python `server.py` 1:1 对齐。
fn assert_tool_annotations(
    tool: &Tool,
    expected_title: &str,
    read_only: bool,
    destructive: bool,
    idempotent: bool,
    open_world: bool,
) {
    let annotations = tool
        .annotations
        .as_ref()
        .unwrap_or_else(|| panic!("工具 {} 缺少 annotations", tool.name));
    assert_eq!(annotations.title.as_deref(), Some(expected_title));
    assert_eq!(annotations.read_only_hint, Some(read_only));
    assert_eq!(annotations.destructive_hint, Some(destructive));
    assert_eq!(annotations.idempotent_hint, Some(idempotent));
    assert_eq!(annotations.open_world_hint, Some(open_world));
}

/// 断言输入 Schema 的必填字段集合完全匹配预期。
fn assert_input_required_fields(tool: &Tool, expected_required: &[&str]) {
    let actual: HashSet<&str> = tool
        .input_schema
        .get("required")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let expected: HashSet<&str> = expected_required.iter().copied().collect();
    assert_eq!(actual, expected, "工具 {} 必填入参不匹配", tool.name);
}

/// 断言输出 Schema 为对象类型且包含全部预期字段。
fn assert_output_schema_fields(tool: &Tool, expected_fields: &[&str]) {
    let schema = tool
        .output_schema
        .as_ref()
        .unwrap_or_else(|| panic!("工具 {} 缺少 output_schema", tool.name));
    assert_eq!(schema.get("type"), Some(&json!("object")));
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .unwrap_or_else(|| panic!("工具 {} 的 output_schema 缺少 properties", tool.name));
    let actual: HashSet<&str> = properties.keys().map(String::as_str).collect();
    let expected: HashSet<&str> = expected_fields.iter().copied().collect();
    assert_eq!(actual, expected, "工具 {} 输出字段不匹配", tool.name);
}

/// 模拟 `scp` 上传成功并通过 `ssh` 返回匹配 SHA256。
struct MockPushRunner {
    expected_sha256: String,
    fail_upload: bool,
}

impl CommandRunner for MockPushRunner {
    fn run<'a>(
        &'a self,
        argv: &'a [String],
        _timeout: f64,
    ) -> Pin<Box<dyn Future<Output = Result<CommandOutput, TransferError>> + Send + 'a>> {
        let program = argv.first().cloned().unwrap_or_default();
        let expected_sha256 = self.expected_sha256.clone();
        let fail_upload = self.fail_upload;
        Box::pin(async move {
            if program == "ssh" {
                return Ok(CommandOutput {
                    exit_code: 0,
                    stdout: expected_sha256,
                    stderr: String::new(),
                });
            }
            if fail_upload {
                return Ok(CommandOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: "scp: /remote/readonly/a.txt: Permission denied".to_owned(),
                });
            }
            Ok(CommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        })
    }

    fn command_exists(&self, _program: &str) -> bool {
        true
    }
}

/// 模拟 `scp` 下载失败返回退出码 1 与标准错误输出。
struct FailingPullRunner;

impl CommandRunner for FailingPullRunner {
    fn run<'a>(
        &'a self,
        _argv: &'a [String],
        _timeout: f64,
    ) -> Pin<Box<dyn Future<Output = Result<CommandOutput, TransferError>> + Send + 'a>> {
        Box::pin(async {
            Ok(CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "scp: /remote/missing.txt: No such file or directory".to_owned(),
            })
        })
    }

    fn command_exists(&self, _program: &str) -> bool {
        true
    }
}

#[tokio::test]
async fn test_mcp_server_metadata_and_tool_registry() {
    let (client, server_handle) = connect_memory_client(TerminalServer::new()).await;

    let peer_info = client.peer_info().expect("客户端应已获取服务端元信息");
    assert!(peer_info.capabilities.tools.is_some());
    let server_info = peer_info
        .server_info
        .as_ref()
        .expect("握手结果应包含 server_info");
    assert_eq!(server_info.name, "gulei-terminal-mcp");
    assert_eq!(server_info.title.as_deref(), Some("Gulei Terminal MCP"));
    assert_eq!(server_info.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(
        server_info.description.as_deref(),
        Some("轻量级事件驱动持久终端与文件传输 MCP 服务")
    );
    let instructions = peer_info
        .instructions
        .as_deref()
        .expect("服务端应返回 instructions");
    assert!(instructions.contains("session_run"));
    assert!(instructions.contains("session_interact"));
    assert!(instructions.contains("file_push / file_pull"));
    assert!(instructions.contains("session_close"));

    let tools = client.list_all_tools().await.expect("list_all_tools 失败");
    let tool_map: HashMap<&str, &Tool> = tools
        .iter()
        .map(|tool| (tool.name.as_ref(), tool))
        .collect();
    let tool_names: HashSet<&str> = tool_map.keys().copied().collect();
    assert_eq!(
        tool_names,
        HashSet::from([
            "session_open",
            "session_run",
            "session_interact",
            "session_list",
            "session_close",
            "file_push",
            "file_pull",
        ])
    );

    assert_tool_annotations(
        tool_map["session_open"],
        "打开持久终端会话",
        false,
        false,
        false,
        true,
    );
    assert_tool_annotations(
        tool_map["session_run"],
        "在会话中结构化执行命令",
        false,
        true,
        false,
        true,
    );
    assert_tool_annotations(
        tool_map["session_interact"],
        "与会话进行交互式读写",
        false,
        true,
        false,
        true,
    );
    assert_tool_annotations(
        tool_map["session_list"],
        "列出全部终端会话",
        true,
        false,
        true,
        false,
    );
    assert_tool_annotations(
        tool_map["session_close"],
        "关闭终端会话",
        false,
        true,
        true,
        false,
    );
    assert_tool_annotations(
        tool_map["file_push"],
        "上传文件或目录到远程主机",
        false,
        true,
        false,
        true,
    );
    assert_tool_annotations(
        tool_map["file_pull"],
        "从远程主机下载文件或目录",
        false,
        false,
        false,
        true,
    );

    let file_pull_desc = tool_map["file_pull"]
        .description
        .as_deref()
        .expect("file_pull 应包含中文说明");
    assert!(file_pull_desc.contains("scp"));
    assert!(file_pull_desc.contains("rsync"));
    assert!(file_pull_desc.contains("嵌套落盘"));

    // 核验输入 Schema 关键字段与枚举定义。
    let open_schema = serde_json::to_value(tool_map["session_open"].input_schema.as_ref())
        .expect("序列化 session_open input_schema 失败");
    let open_props = open_schema["properties"]
        .as_object()
        .expect("session_open input_schema 应包含 properties");
    for key in [
        "command",
        "name",
        "shell",
        "cols",
        "rows",
        "cwd",
        "env",
        "wait_for",
        "ready_timeout",
        "settle_ms",
    ] {
        assert!(
            open_props.contains_key(key),
            "session_open 缺少入参字段 {key}"
        );
    }
    assert_eq!(open_props["cols"]["default"], json!(180));
    assert_eq!(open_props["rows"]["default"], json!(48));
    assert_eq!(open_props["ready_timeout"]["default"], json!(10.0));
    assert_eq!(open_props["settle_ms"]["default"], json!(300));
    let open_schema_text = open_schema.to_string();
    assert!(open_schema_text.contains("\"posix\""));
    assert!(open_schema_text.contains("\"powershell\""));

    let interact_schema = serde_json::to_value(tool_map["session_interact"].input_schema.as_ref())
        .expect("序列化 session_interact input_schema 失败");
    let interact_schema_text = interact_schema.to_string();
    for ctrl in ["\"c\"", "\"d\"", "\"z\"", "\"l\""] {
        assert!(
            interact_schema_text.contains(ctrl),
            "session_interact input_schema 缺少控制字符枚举值 {ctrl}"
        );
    }

    // 核验全部 7 个工具的必填入参集合与默认值完全对齐 Python server.py。
    assert_input_required_fields(tool_map["session_open"], &[]);
    assert_input_required_fields(tool_map["session_run"], &["session_id", "command"]);
    assert_input_required_fields(tool_map["session_interact"], &["session_id"]);
    assert_input_required_fields(tool_map["session_list"], &[]);
    assert_input_required_fields(tool_map["session_close"], &[]);
    assert_input_required_fields(
        tool_map["file_push"],
        &["host", "local_path", "remote_path"],
    );
    assert_input_required_fields(
        tool_map["file_pull"],
        &["host", "remote_path", "local_path"],
    );

    let run_props = tool_map["session_run"].input_schema["properties"]
        .as_object()
        .expect("session_run input_schema 应包含 properties");
    assert_eq!(run_props["timeout"]["default"], json!(30.0));
    assert_eq!(run_props["strip_ansi"]["default"], json!(true));
    assert_eq!(run_props["max_chars"]["default"], json!(32000));
    assert_eq!(run_props["force"]["default"], json!(false));

    let interact_props = interact_schema["properties"]
        .as_object()
        .expect("session_interact input_schema 应包含 properties");
    assert_eq!(interact_props["input_text"]["default"], json!(""));
    assert_eq!(interact_props["append_newline"]["default"], json!(false));
    assert_eq!(interact_props["timeout"]["default"], json!(15.0));
    assert_eq!(interact_props["settle_ms"]["default"], json!(200));
    assert_eq!(interact_props["strip_ansi"]["default"], json!(true));
    assert_eq!(interact_props["max_chars"]["default"], json!(32000));

    let push_props = tool_map["file_push"].input_schema["properties"]
        .as_object()
        .expect("file_push input_schema 应包含 properties");
    assert_eq!(push_props["recursive"]["default"], json!(false));
    assert_eq!(push_props["use_rsync"]["default"], json!(false));
    assert_eq!(push_props["verify_checksum"]["default"], json!(true));
    assert_eq!(push_props["timeout"]["default"], json!(120.0));

    let pull_props = tool_map["file_pull"].input_schema["properties"]
        .as_object()
        .expect("file_pull input_schema 应包含 properties");
    assert_eq!(pull_props["recursive"]["default"], json!(false));
    assert_eq!(pull_props["use_rsync"]["default"], json!(false));
    assert_eq!(pull_props["verify_checksum"]["default"], json!(true));
    assert_eq!(pull_props["timeout"]["default"], json!(120.0));

    // 核验全部 7 个工具的输出 Schema 字段与 Python server.py 完全一致。
    assert_output_schema_fields(
        tool_map["session_open"],
        &[
            "session_id",
            "name",
            "command",
            "shell",
            "pid",
            "alive",
            "ready",
            "initial_output",
            "warning",
        ],
    );
    assert_output_schema_fields(
        tool_map["session_run"],
        &[
            "session_id",
            "output",
            "exit_code",
            "timed_out",
            "truncated",
            "duration_ms",
        ],
    );
    assert_output_schema_fields(
        tool_map["session_interact"],
        &[
            "session_id",
            "output",
            "matched",
            "match_text",
            "timed_out",
            "eof",
            "truncated",
            "duration_ms",
        ],
    );
    assert_output_schema_fields(tool_map["session_list"], &["count", "sessions"]);
    assert_output_schema_fields(
        tool_map["session_close"],
        &["closed_count", "session_id", "exit_code"],
    );
    let transfer_fields = [
        "direction",
        "host",
        "local_path",
        "remote_path",
        "method",
        "files_transferred",
        "bytes_transferred",
        "sha256",
        "verified",
        "verify_note",
        "duration_ms",
        "detail",
    ];
    assert_output_schema_fields(tool_map["file_push"], &transfer_fields);
    assert_output_schema_fields(tool_map["file_pull"], &transfer_fields);

    let list_output_text = serde_json::to_string(
        tool_map["session_list"]
            .output_schema
            .as_ref()
            .expect("session_list 应包含 output_schema")
            .as_ref(),
    )
    .expect("序列化 session_list output_schema 失败");
    for field in [
        "session_id",
        "name",
        "command",
        "shell",
        "alive",
        "ready",
        "exit_code",
        "pid",
        "cols",
        "rows",
        "created_at",
        "last_active_at",
        "buffer_chars",
    ] {
        assert!(
            list_output_text.contains(&format!("\"{field}\"")),
            "session_list output_schema 缺少 SessionSummaryOutput 字段 {field}"
        );
    }

    shutdown_memory_pair(client, server_handle).await;
}

#[tokio::test]
async fn test_mcp_server_protocol_results_and_error_passthrough() {
    let (client, server_handle) = connect_memory_client(TerminalServer::new()).await;

    // 1. 验证 Result<Json<T>, String> 成功分支同时填充 structured_content 与 content 文本块（支持空对象与省略 arguments）。
    let list_res = client
        .call_tool(CallToolRequestParams::new("session_list").with_arguments(object!({})))
        .await
        .expect("session_list 协议调用失败");
    assert_eq!(list_res.is_error, Some(false));
    let list_sc = list_res
        .structured_content
        .as_ref()
        .expect("成功响应应填充 structured_content");
    assert_eq!(list_sc, &json!({ "count": 0, "sessions": [] }));
    let list_text = join_text_blocks(&list_res);
    let parsed_list_text: Value =
        serde_json::from_str(&list_text).expect("成功响应 content 文本块应为合法 JSON");
    assert_eq!(&parsed_list_text, list_sc);

    let list_no_args_res = client
        .call_tool(CallToolRequestParams::new("session_list"))
        .await
        .expect("无 arguments 调用 session_list 失败");
    assert_eq!(list_no_args_res.is_error, Some(false));
    assert_eq!(
        list_no_args_res.structured_content,
        Some(json!({ "count": 0, "sessions": [] }))
    );

    // 2. 验证 session_close(close_all=true) 成功结构化返回。
    let close_all_res = client
        .call_tool(
            CallToolRequestParams::new("session_close")
                .with_arguments(object!({ "close_all": true })),
        )
        .await
        .expect("session_close(close_all=true) 协议调用失败");
    assert_eq!(close_all_res.is_error, Some(false));
    assert_eq!(
        close_all_res.structured_content,
        Some(json!({ "closed_count": 0, "session_id": null, "exit_code": null }))
    );

    // 3. 验证 session_close 缺少 session_id（无论传 {} 或省略 arguments）时返回工具级错误并完整透传中文原因。
    for params in [
        CallToolRequestParams::new("session_close").with_arguments(object!({})),
        CallToolRequestParams::new("session_close"),
    ] {
        let missing_id_res = client
            .call_tool(params)
            .await
            .expect("缺少 session_id 应返回 CallToolResult 而非 JSON-RPC 协议错误");
        assert_eq!(missing_id_res.is_error, Some(true));
        assert!(missing_id_res.structured_content.is_none());
        assert_eq!(
            join_text_blocks(&missing_id_res),
            "请提供 session_id，或将 close_all 设为 True"
        );
    }

    // 4. 验证空字符串与显式 null 的 session_id 同样触发参数校验透传。
    for params in [
        CallToolRequestParams::new("session_close").with_arguments(object!({ "session_id": "" })),
        CallToolRequestParams::new("session_close")
            .with_arguments(object!({ "session_id": null, "close_all": false })),
    ] {
        let empty_id_res = client
            .call_tool(params)
            .await
            .expect("空或 null session_id 应返回 CallToolResult");
        assert_eq!(empty_id_res.is_error, Some(true));
        assert_eq!(
            join_text_blocks(&empty_id_res),
            "请提供 session_id，或将 close_all 设为 True"
        );
    }

    // 5. 验证 SessionError::NotFound 透传，同时覆盖显式 null 可空字段与 -1 负值参数兼容。
    let not_found_res = client
        .call_tool(
            CallToolRequestParams::new("session_close")
                .with_arguments(object!({ "session_id": "s-missing" })),
        )
        .await
        .expect("未找到会话应返回工具级错误");
    assert_eq!(not_found_res.is_error, Some(true));
    assert!(join_text_blocks(&not_found_res).contains("未找到会话：s-missing"));

    let run_not_found_res = client
        .call_tool(
            CallToolRequestParams::new("session_run").with_arguments(object!({
                "session_id": "s-missing",
                "command": "echo hi",
                "shell": null,
                "max_chars": -1
            })),
        )
        .await
        .expect("session_run 传入 null shell 与 max_chars=-1 应通过反序列化并透传业务错误");
    assert_eq!(run_not_found_res.is_error, Some(true));
    assert!(join_text_blocks(&run_not_found_res).contains("未找到会话：s-missing"));

    let interact_not_found_res = client
        .call_tool(
            CallToolRequestParams::new("session_interact").with_arguments(object!({
                "session_id": "s-missing",
                "control_char": null,
                "wait_for": null,
                "settle_ms": -1,
                "max_chars": -1
            })),
        )
        .await
        .expect("session_interact 传入 null 与 -1 参数应通过反序列化并透传业务错误");
    assert_eq!(interact_not_found_res.is_error, Some(true));
    assert!(join_text_blocks(&interact_not_found_res).contains("未找到会话：s-missing"));

    // 6. 验证非法枚举入参由 rmcp ToolRouter 转为工具级错误并保留反序列化详情。
    let invalid_enum_res = client
        .call_tool(
            CallToolRequestParams::new("session_open")
                .with_arguments(object!({ "shell": "invalid-shell" })),
        )
        .await
        .expect("非法枚举参数应返回工具级错误");
    assert_eq!(invalid_enum_res.is_error, Some(true));
    assert!(join_text_blocks(&invalid_enum_res).contains("failed to deserialize parameters"));

    shutdown_memory_pair(client, server_handle).await;
}

#[test]
fn test_cli_version_flag() {
    let output = Command::new(env!("CARGO_BIN_EXE_gulei-terminal-mcp"))
        .arg("--version")
        .output()
        .expect("执行 gulei-terminal-mcp --version 失败");
    assert!(output.status.success(), "--version 应以 0 退出");
    let stdout = String::from_utf8(output.stdout).expect("--version 输出应为合法 UTF-8");
    assert_eq!(
        stdout,
        format!("gulei-terminal-mcp {}\n", env!("CARGO_PKG_VERSION"))
    );
}

#[tokio::test]
async fn test_stdio_binary_protocol_handshake_and_shutdown() {
    let transport = TokioChildProcess::new(tokio::process::Command::new(env!(
        "CARGO_BIN_EXE_gulei-terminal-mcp"
    )))
    .expect("启动 gulei-terminal-mcp 子进程失败");
    let client = ().serve(transport).await.expect("通过 stdio 连接 gulei-terminal-mcp 失败");

    let tools = client
        .list_all_tools()
        .await
        .expect("stdio list_all_tools 失败");
    assert_eq!(tools.len(), 7);

    let list_res = client
        .call_tool(CallToolRequestParams::new("session_list"))
        .await
        .expect("stdio session_list 调用失败");
    assert_eq!(list_res.is_error, Some(false));
    assert_eq!(
        list_res.structured_content,
        Some(json!({ "count": 0, "sessions": [] }))
    );

    let err_res = client
        .call_tool(CallToolRequestParams::new("session_close"))
        .await
        .expect("stdio session_close 空参数调用失败");
    assert_eq!(err_res.is_error, Some(true));
    assert_eq!(
        join_text_blocks(&err_res),
        "请提供 session_id，或将 close_all 设为 True"
    );

    client
        .cancel()
        .await
        .expect("关闭 stdio MCP 子进程客户端失败");
}

#[tokio::test]
async fn test_mcp_server_file_push_and_pull_via_mock_runner() {
    let tmp_dir = TempDir::new().expect("创建临时目录失败");
    let local_file = tmp_dir.path().join("upload.txt");
    let payload = b"hello-gulei-terminal-mcp\n";
    std::fs::write(&local_file, payload).expect("写入本地测试文件失败");
    let expected_sha256: String = Sha256::digest(payload)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();

    // 1. 验证 file_push 经由 mock CommandRunner 成功上传并完成 SHA256 校验。
    let push_server = TerminalServer::with_components(
        SessionManager::new(),
        Arc::new(MockPushRunner {
            expected_sha256: expected_sha256.clone(),
            fail_upload: false,
        }),
    );
    let (push_client, push_handle) = connect_memory_client(push_server).await;

    let push_res = push_client
        .call_tool(
            CallToolRequestParams::new("file_push").with_arguments(object!({
                "host": "demo-host",
                "local_path": local_file.to_string_lossy().to_string(),
                "remote_path": "/remote/upload.txt"
            })),
        )
        .await
        .expect("file_push 调用失败");
    assert_eq!(push_res.is_error, Some(false));
    let push_sc = push_res
        .structured_content
        .as_ref()
        .expect("file_push 成功响应应包含 structured_content");
    assert_eq!(push_sc["direction"], json!("push"));
    assert_eq!(push_sc["host"], json!("demo-host"));
    assert_eq!(push_sc["remote_path"], json!("/remote/upload.txt"));
    assert_eq!(push_sc["method"], json!("scp"));
    assert_eq!(push_sc["files_transferred"], json!(1));
    assert_eq!(push_sc["bytes_transferred"], json!(payload.len()));
    assert_eq!(push_sc["sha256"], json!(expected_sha256));
    assert_eq!(push_sc["verified"], json!(true));
    let parsed_push_text: Value = serde_json::from_str(&join_text_blocks(&push_res))
        .expect("file_push content 应为合法 JSON");
    assert_eq!(&parsed_push_text, push_sc);

    shutdown_memory_pair(push_client, push_handle).await;

    // 2. 验证 file_push 失败时通过工具级错误完整透传退出码与 stderr。
    let fail_push_server = TerminalServer::with_components(
        SessionManager::new(),
        Arc::new(MockPushRunner {
            expected_sha256,
            fail_upload: true,
        }),
    );
    let (fail_push_client, fail_push_handle) = connect_memory_client(fail_push_server).await;

    let fail_push_res = fail_push_client
        .call_tool(
            CallToolRequestParams::new("file_push").with_arguments(object!({
                "host": "demo-host",
                "local_path": local_file.to_string_lossy().to_string(),
                "remote_path": "/remote/readonly/a.txt"
            })),
        )
        .await
        .expect("file_push 失败应返回工具级错误");
    assert_eq!(fail_push_res.is_error, Some(true));
    let push_err_text = join_text_blocks(&fail_push_res);
    assert!(
        push_err_text.contains("退出码 1"),
        "file_push 错误信息缺少退出码：{push_err_text}"
    );
    assert!(
        push_err_text.contains("Permission denied"),
        "file_push 错误信息缺少 stderr：{push_err_text}"
    );

    shutdown_memory_pair(fail_push_client, fail_push_handle).await;

    // 3. 验证跨平台 file_pull 失败透传退出码/stderr 并自动清理本次新建的空目录。
    let missing_dir = tmp_dir.path().join("pull_cleanup_dir");
    let target_file = missing_dir.join("a.txt");
    let pull_server =
        TerminalServer::with_components(SessionManager::new(), Arc::new(FailingPullRunner));
    let (pull_client, pull_handle) = connect_memory_client(pull_server).await;

    let pull_res = pull_client
        .call_tool(
            CallToolRequestParams::new("file_pull").with_arguments(object!({
                "host": "win-host",
                "remote_path": "/remote/missing.txt",
                "local_path": target_file.to_string_lossy().to_string()
            })),
        )
        .await
        .expect("file_pull 失败应返回工具级错误");
    assert_eq!(pull_res.is_error, Some(true));
    let pull_err_text = join_text_blocks(&pull_res);
    assert!(
        pull_err_text.contains("退出码 1"),
        "file_pull 错误信息缺少退出码：{pull_err_text}"
    );
    assert!(
        pull_err_text.contains("No such file or directory"),
        "file_pull 错误信息缺少 stderr：{pull_err_text}"
    );
    assert!(!missing_dir.exists(), "失败后不应残留本次新建的空目录");

    shutdown_memory_pair(pull_client, pull_handle).await;
}

#[cfg(unix)]
#[tokio::test]
async fn test_mcp_server_end_to_end_session_tools() {
    let (client, server_handle) = connect_memory_client(TerminalServer::new()).await;

    let tools_res = client.list_tools(None).await.expect("list_tools 失败");
    let tool_names: HashSet<&str> = tools_res
        .tools
        .iter()
        .map(|tool| tool.name.as_ref())
        .collect();
    assert_eq!(
        tool_names,
        HashSet::from([
            "session_open",
            "session_run",
            "session_interact",
            "session_list",
            "session_close",
            "file_push",
            "file_pull",
        ])
    );

    let open_res = client
        .call_tool(
            CallToolRequestParams::new("session_open").with_arguments(object!({
                "command": "/bin/sh",
                "name": "mcp-e2e",
                "settle_ms": 100
            })),
        )
        .await
        .expect("session_open 调用失败");
    assert_eq!(open_res.is_error, Some(false));
    let open_sc = open_res
        .structured_content
        .as_ref()
        .expect("session_open 缺少 structured_content");
    let session_id = open_sc["session_id"]
        .as_str()
        .expect("session_id 应为字符串")
        .to_owned();
    assert_eq!(open_sc["alive"], json!(true));

    let list_res = client
        .call_tool(CallToolRequestParams::new("session_list").with_arguments(object!({})))
        .await
        .expect("session_list 调用失败");
    let list_sc = list_res
        .structured_content
        .as_ref()
        .expect("session_list 缺少 structured_content");
    assert_eq!(list_sc["count"], json!(1));

    let run_res = client
        .call_tool(
            CallToolRequestParams::new("session_run").with_arguments(object!({
                "session_id": session_id,
                "command": "echo MCP_V2_OK",
                "shell": null,
                "max_chars": -1
            })),
        )
        .await
        .expect("session_run 调用失败");
    assert_eq!(run_res.is_error, Some(false));
    let run_sc = run_res
        .structured_content
        .as_ref()
        .expect("session_run 缺少 structured_content");
    assert_eq!(run_sc["exit_code"], json!(0));
    assert_eq!(run_sc["output"], json!("MCP_V2_OK\n"));

    let interact_res = client
        .call_tool(
            CallToolRequestParams::new("session_interact").with_arguments(object!({
                "session_id": session_id,
                "input_text": "echo INTERACT_OK",
                "append_newline": true,
                "wait_for": "INTERACT_OK",
                "timeout": 3.0
            })),
        )
        .await
        .expect("session_interact 调用失败");
    assert_eq!(interact_res.is_error, Some(false));
    let interact_sc = interact_res
        .structured_content
        .as_ref()
        .expect("session_interact 缺少 structured_content");
    assert_eq!(interact_sc["matched"], json!(true));

    let ctrl_res = client
        .call_tool(
            CallToolRequestParams::new("session_interact").with_arguments(object!({
                "session_id": session_id,
                "control_char": "c",
                "settle_ms": 100,
                "timeout": 2.0
            })),
        )
        .await
        .expect("session_interact(control_char=c) 调用失败");
    assert_eq!(ctrl_res.is_error, Some(false));

    let close_res = client
        .call_tool(
            CallToolRequestParams::new("session_close").with_arguments(object!({
                "session_id": session_id
            })),
        )
        .await
        .expect("session_close 调用失败");
    assert_eq!(close_res.is_error, Some(false));
    let close_sc = close_res
        .structured_content
        .as_ref()
        .expect("session_close 缺少 structured_content");
    assert_eq!(close_sc["closed_count"], json!(1));

    let list_after = client
        .call_tool(CallToolRequestParams::new("session_list").with_arguments(object!({})))
        .await
        .expect("关闭后 session_list 调用失败");
    let list_after_sc = list_after
        .structured_content
        .as_ref()
        .expect("关闭后 session_list 缺少 structured_content");
    assert_eq!(list_after_sc["count"], json!(0));

    shutdown_memory_pair(client, server_handle).await;
}

#[cfg(unix)]
#[tokio::test]
async fn test_mcp_server_exposes_tool_error_details_and_unready_warning() {
    let tmp_dir = TempDir::new().expect("创建临时目录失败");
    let missing_dir = tmp_dir.path().join("missing_dir");
    let target_file = missing_dir.join("a.txt");

    let server =
        TerminalServer::with_components(SessionManager::new(), Arc::new(FailingPullRunner));
    let (client, server_handle) = connect_memory_client(server).await;

    let pull_res = client
        .call_tool(
            CallToolRequestParams::new("file_pull").with_arguments(object!({
                "host": "win-host",
                "remote_path": "/remote/missing.txt",
                "local_path": target_file.to_string_lossy().to_string()
            })),
        )
        .await
        .expect("file_pull 失败应返回工具级错误");
    assert_eq!(pull_res.is_error, Some(true));
    let joined = join_text_blocks(&pull_res);
    assert!(joined.contains("退出码 1"), "错误信息缺少退出码：{joined}");
    assert!(
        joined.contains("No such file or directory"),
        "错误信息缺少 stderr：{joined}"
    );
    assert!(!missing_dir.exists(), "失败后不应残留本次新建的空目录");

    let hang_open = client
        .call_tool(
            CallToolRequestParams::new("session_open").with_arguments(object!({
                "command": "sleep 10",
                "ready_timeout": 0.2,
                "settle_ms": 50
            })),
        )
        .await
        .expect("挂起会话 session_open 调用失败");
    assert_eq!(hang_open.is_error, Some(false));
    let hang_sc = hang_open
        .structured_content
        .as_ref()
        .expect("挂起会话 session_open 缺少 structured_content");
    assert_eq!(hang_sc["ready"], json!(false));
    assert!(
        !hang_sc["warning"].is_null(),
        "未就绪挂起会话应返回非空 warning"
    );
    let sid = hang_sc["session_id"]
        .as_str()
        .expect("session_id 应为字符串")
        .to_owned();

    let run_blocked = client
        .call_tool(
            CallToolRequestParams::new("session_run").with_arguments(object!({
                "session_id": sid,
                "command": "echo hi",
                "timeout": 1.0
            })),
        )
        .await
        .expect("未就绪会话 session_run 应返回工具级错误");
    assert_eq!(run_blocked.is_error, Some(true));
    let run_text = join_text_blocks(&run_blocked);
    assert!(
        run_text.contains("尚未就绪"),
        "未就绪拦截文案不符合预期：{run_text}"
    );

    let _ = client
        .call_tool(
            CallToolRequestParams::new("session_close").with_arguments(object!({
                "session_id": sid
            })),
        )
        .await
        .expect("清理挂起会话失败");

    shutdown_memory_pair(client, server_handle).await;
}

#[cfg(unix)]
#[tokio::test]
async fn test_stdio_binary_sigterm_exits_promptly_and_cleans_sessions() {
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let mut server_proc = tokio::process::Command::new(env!("CARGO_BIN_EXE_gulei-terminal-mcp"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("启动 gulei-terminal-mcp 子进程失败");

    let server_pid = server_proc.id().expect("应获取到服务端 PID") as libc::pid_t;
    let mut stdin = server_proc.stdin.take().expect("应获取到服务端 stdin");
    let stdout = server_proc.stdout.take().expect("应获取到服务端 stdout");
    let mut reader = BufReader::new(stdout);

    // 1. 完成标准 MCP 初始化握手。
    let init_req = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "sigterm-test", "version": "0.1.0" }
        }
    }))
    .expect("序列化 initialize 请求失败");
    stdin
        .write_all(format!("{init_req}\n").as_bytes())
        .await
        .expect("写入 initialize 请求失败");
    stdin.flush().await.expect("刷新 stdin 失败");

    let mut init_line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut init_line))
        .await
        .expect("等待 initialize 响应超时")
        .expect("读取 initialize 响应失败");
    assert!(
        init_line.contains("\"id\":1"),
        "未收到合法 initialize 响应：{init_line}"
    );

    let initialized = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    }))
    .expect("序列化 initialized 通知失败");
    stdin
        .write_all(format!("{initialized}\n").as_bytes())
        .await
        .expect("写入 initialized 通知失败");

    // 2. 启动一个长耗时子进程会话，获取其真实 PID。
    let open_req = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "session_open",
            "arguments": {
                "command": "sleep 60",
                "settle_ms": 0
            }
        }
    }))
    .expect("序列化 session_open 请求失败");
    stdin
        .write_all(format!("{open_req}\n").as_bytes())
        .await
        .expect("写入 session_open 请求失败");
    stdin.flush().await.expect("刷新 stdin 失败");

    let mut open_line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut open_line))
        .await
        .expect("等待 session_open 响应超时")
        .expect("读取 session_open 响应失败");
    let open_json: Value = serde_json::from_str(&open_line).expect("解析 session_open 响应失败");
    let child_pid = open_json["result"]["structuredContent"]["pid"]
        .as_i64()
        .expect("session_open 响应应包含子进程 pid") as libc::pid_t;
    assert!(child_pid > 0, "子进程 PID 应大于 0");

    // 3. 故意保持 stdin 打开并发送 SIGTERM，验证服务端不会卡死在 Runtime::drop，且彻底回收子进程。
    // SAFETY: server_pid 为本测试刚拉起的子进程有效 PID。
    let kill_rc = unsafe { libc::kill(server_pid, libc::SIGTERM) };
    assert_eq!(kill_rc, 0, "向服务端发送 SIGTERM 失败");

    let status = tokio::time::timeout(Duration::from_secs(4), server_proc.wait())
        .await
        .expect("保持 stdin 打开时服务端收到 SIGTERM 应在 4 秒内退出，不得挂死在 Runtime::drop")
        .expect("等待服务端退出失败");
    assert!(
        status.success(),
        "服务端收到 SIGTERM 优雅退出应返回 0，实际状态：{status:?}"
    );

    // 保持 stdin 直到服务端已彻底退出后再释放，确保并非靠关闭 stdin 才解除阻塞。
    drop(stdin);

    // 校验会话子进程已被彻底清理，无孤儿进程残留。
    let mut gone = false;
    for _ in 0..20 {
        // SAFETY: kill(pid, 0) 仅检测进程是否存在，不投递信号。
        let probe = unsafe { libc::kill(child_pid, 0) };
        if probe == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        gone,
        "服务端收到 SIGTERM 退出后仍残留会话子进程 PID {child_pid}"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn test_mcp_server_windows_conpty_powershell_and_cmd_end_to_end() {
    let (client, server_handle) = connect_memory_client(TerminalServer::new()).await;

    // 1. 验证 Windows 默认 PowerShell 在 ConPTY 下自动完成初始光标握手并正常执行结构化命令。
    let open_ps = client
        .call_tool(
            CallToolRequestParams::new("session_open").with_arguments(object!({
                "name": "win-conpty-ps-e2e",
                "shell": "powershell",
                "ready_timeout": 15.0,
                "settle_ms": 300
            })),
        )
        .await
        .expect("Windows PowerShell session_open 调用失败");
    assert_eq!(open_ps.is_error, Some(false));
    let ps_sc = open_ps
        .structured_content
        .as_ref()
        .expect("PowerShell session_open 缺少 structured_content");
    assert_eq!(ps_sc["alive"], json!(true));
    assert_eq!(ps_sc["ready"], json!(true));
    let ps_initial = ps_sc["initial_output"]
        .as_str()
        .expect("initial_output 应为字符串");
    assert!(
        !ps_initial.trim().is_empty(),
        "ConPTY 启动握手后 PowerShell 初始输出不应为空"
    );
    let ps_sid = ps_sc["session_id"]
        .as_str()
        .expect("session_id 应为字符串")
        .to_owned();

    let run_ok = client
        .call_tool(
            CallToolRequestParams::new("session_run").with_arguments(object!({
                "session_id": ps_sid,
                "command": "Write-Output 'CONPTY_E2E_OK'",
                "timeout": 15.0
            })),
        )
        .await
        .expect("PowerShell session_run 调用失败");
    assert_eq!(run_ok.is_error, Some(false));
    let run_ok_sc = run_ok
        .structured_content
        .as_ref()
        .expect("PowerShell session_run 缺少 structured_content");
    assert_eq!(run_ok_sc["timed_out"], json!(false));
    assert_eq!(run_ok_sc["exit_code"], json!(0));
    assert_eq!(
        run_ok_sc["output"].as_str().map(str::trim_end),
        Some("CONPTY_E2E_OK")
    );

    let run_multiline = client
        .call_tool(
            CallToolRequestParams::new("session_run").with_arguments(object!({
                "session_id": ps_sid,
                "command": "Write-Output 'LINE_1'\nWrite-Output ''\nWrite-Output 'LINE_2'",
                "timeout": 15.0
            })),
        )
        .await
        .expect("PowerShell 多行 session_run 调用失败");
    assert_eq!(run_multiline.is_error, Some(false));
    let run_multiline_sc = run_multiline
        .structured_content
        .as_ref()
        .expect("PowerShell 多行 session_run 缺少 structured_content");
    assert_eq!(run_multiline_sc["timed_out"], json!(false));
    assert_eq!(run_multiline_sc["exit_code"], json!(0));
    assert_eq!(
        run_multiline_sc["output"].as_str().map(str::trim_end),
        Some("LINE_1\n\nLINE_2")
    );

    let run_nonzero = client
        .call_tool(
            CallToolRequestParams::new("session_run").with_arguments(object!({
                "session_id": ps_sid,
                "command": "cmd /c exit 7",
                "timeout": 15.0
            })),
        )
        .await
        .expect("PowerShell 非零退出码 session_run 调用失败");
    assert_eq!(run_nonzero.is_error, Some(false));
    let run_nonzero_sc = run_nonzero
        .structured_content
        .as_ref()
        .expect("PowerShell 非零退出码 session_run 缺少 structured_content");
    assert_eq!(run_nonzero_sc["timed_out"], json!(false));
    assert_eq!(run_nonzero_sc["exit_code"], json!(7));

    let close_ps = client
        .call_tool(
            CallToolRequestParams::new("session_close").with_arguments(object!({
                "session_id": ps_sid
            })),
        )
        .await
        .expect("关闭 PowerShell 会话失败");
    assert_eq!(close_ps.is_error, Some(false));
    assert_eq!(
        close_ps
            .structured_content
            .as_ref()
            .and_then(|sc| sc.get("closed_count")),
        Some(&json!(1))
    );

    // 2. 验证 cmd.exe 在 ConPTY 下同样不会卡在初始空输出，且可正常交互执行命令。
    let open_cmd = client
        .call_tool(
            CallToolRequestParams::new("session_open").with_arguments(object!({
                "command": "cmd.exe",
                "name": "win-conpty-cmd-e2e",
                "shell": "posix",
                "ready_timeout": 15.0,
                "settle_ms": 300
            })),
        )
        .await
        .expect("Windows cmd.exe session_open 调用失败");
    assert_eq!(open_cmd.is_error, Some(false));
    let cmd_sc = open_cmd
        .structured_content
        .as_ref()
        .expect("cmd.exe session_open 缺少 structured_content");
    assert_eq!(cmd_sc["alive"], json!(true));
    assert_eq!(cmd_sc["ready"], json!(true));
    let cmd_initial = cmd_sc["initial_output"]
        .as_str()
        .expect("cmd.exe initial_output 应为字符串");
    assert!(
        !cmd_initial.trim().is_empty(),
        "ConPTY 启动握手后 cmd.exe 初始输出不应为空"
    );
    let cmd_sid = cmd_sc["session_id"]
        .as_str()
        .expect("cmd.exe session_id 应为字符串")
        .to_owned();

    let interact_cmd = client
        .call_tool(
            CallToolRequestParams::new("session_interact").with_arguments(object!({
                "session_id": cmd_sid,
                "input_text": "echo CMD_CONPTY_E2E_OK",
                "append_newline": true,
                "wait_for": "CMD_CONPTY_E2E_OK",
                "timeout": 10.0
            })),
        )
        .await
        .expect("cmd.exe session_interact 调用失败");
    assert_eq!(interact_cmd.is_error, Some(false));
    let interact_cmd_sc = interact_cmd
        .structured_content
        .as_ref()
        .expect("cmd.exe session_interact 缺少 structured_content");
    assert_eq!(interact_cmd_sc["matched"], json!(true));
    assert_eq!(interact_cmd_sc["timed_out"], json!(false));

    let close_cmd = client
        .call_tool(
            CallToolRequestParams::new("session_close").with_arguments(object!({
                "session_id": cmd_sid
            })),
        )
        .await
        .expect("关闭 cmd.exe 会话失败");
    assert_eq!(close_cmd.is_error, Some(false));
    assert_eq!(
        close_cmd
            .structured_content
            .as_ref()
            .and_then(|sc| sc.get("closed_count")),
        Some(&json!(1))
    );

    // 3. 验证 ConPTY 下静默挂起子进程不会被初始化 ANSI 控制序列误判为 ready=true。
    let open_silent = client
        .call_tool(
            CallToolRequestParams::new("session_open").with_arguments(object!({
                "command": "powershell.exe -NoLogo -NoProfile -Command \"Start-Sleep -Seconds 15\"",
                "name": "win-conpty-silent-e2e",
                "shell": "powershell",
                "ready_timeout": 1.0,
                "settle_ms": 150
            })),
        )
        .await
        .expect("Windows 静默挂起 session_open 调用失败");
    assert_eq!(open_silent.is_error, Some(false));
    let silent_sc = open_silent
        .structured_content
        .as_ref()
        .expect("静默挂起 session_open 缺少 structured_content");
    assert_eq!(silent_sc["alive"], json!(true));
    assert_eq!(
        silent_sc["ready"],
        json!(false),
        "ConPTY 纯 ANSI 初始化序列不应将静默挂起子进程误判为就绪"
    );
    assert!(
        !silent_sc["warning"].is_null(),
        "静默挂起会话应返回非空 warning"
    );
    let silent_sid = silent_sc["session_id"]
        .as_str()
        .expect("静默挂起 session_id 应为字符串")
        .to_owned();
    let close_silent = client
        .call_tool(
            CallToolRequestParams::new("session_close").with_arguments(object!({
                "session_id": silent_sid
            })),
        )
        .await
        .expect("关闭静默挂起会话失败");
    assert_eq!(close_silent.is_error, Some(false));
    assert_eq!(
        close_silent
            .structured_content
            .as_ref()
            .and_then(|sc| sc.get("closed_count")),
        Some(&json!(1))
    );

    shutdown_memory_pair(client, server_handle).await;
}
