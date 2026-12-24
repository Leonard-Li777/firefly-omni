//! `firefly-omni-mcp` — 轨道 A 开源 MCP stdio 服务端（协议版本 2024-11-05）
//!
//! 契约（Ticket 02）：
//! - 三套互斥 feature：`ce-lite`（默认 <= 8 MB，零 ML）、`ce-extract`、`pro`；
//! - 严禁向 `stdout` 写入任何日志、诊断或 panic 信息，日志与 panic 统一输出至 `stderr`；
//! - JSON-RPC 2.0 通知消息（无 `id` 字段，如 `notifications/initialized`）严格静默，响应 0 字节；
//! - 统一 `PathGuard` 沙箱门禁：仅允许访问 `--allowed-root` 白名单目录（未显式指定时默认锁定当前工作目录 `cwd`）。

#[cfg(all(feature = "ce-lite", feature = "ce-extract"))]
compile_error!("omni-mcp: features `ce-lite` and `ce-extract` are mutually exclusive.");

#[cfg(all(feature = "ce-lite", feature = "pro"))]
compile_error!("omni-mcp: features `ce-lite` and `pro` are mutually exclusive.");

#[cfg(all(feature = "ce-extract", feature = "pro"))]
compile_error!("omni-mcp: features `ce-extract` and `pro` are mutually exclusive.");

#[cfg(not(any(feature = "ce-lite", feature = "ce-extract", feature = "pro")))]
compile_error!("omni-mcp: exactly one of `ce-lite`, `ce-extract`, or `pro` must be enabled.");

use anyhow::Result;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const PROTOCOL_VERSION: &str = "2024-11-05";
const SERVER_NAME: &str = "firefly-omni-mcp";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 统一路径沙箱门禁：所有文件读取与目录搜索必须在允许的根目录列表内。
#[derive(Debug, Clone)]
pub struct PathGuard {
    allowed_roots: Vec<PathBuf>,
}

impl PathGuard {
    pub fn new(roots: Vec<PathBuf>) -> Result<Self> {
        let mut resolved = Vec::new();
        for r in roots {
            let canon = dunce::canonicalize(&r).unwrap_or(r);
            resolved.push(canon);
        }
        if resolved.is_empty() {
            let cwd = std::env::current_dir()?;
            resolved.push(dunce::canonicalize(&cwd).unwrap_or(cwd));
        }
        Ok(Self {
            allowed_roots: resolved,
        })
    }

    pub fn validate(&self, raw_path: &str) -> Result<PathBuf, String> {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return Err("Path cannot be empty".to_string());
        }
        let candidate = Path::new(trimmed);
        let canonical = dunce::canonicalize(candidate)
            .map_err(|e| format!("Path does not exist or cannot be accessed: {e}"))?;
        let canonical_str = canonical.to_string_lossy();

        let allowed = self.allowed_roots.iter().any(|root| {
            omni_fs_search::path_is_under_dir(&canonical_str, &root.to_string_lossy())
        });
        if !allowed {
            return Err(format!(
                "Access denied: path '{trimmed}' is outside allowed roots"
            ));
        }
        Ok(canonical)
    }

    pub fn default_root(&self) -> &Path {
        &self.allowed_roots[0]
    }
}

fn parse_allowed_roots_from_args<I: IntoIterator<Item = String>>(args: I) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--allowed-root" {
            if let Some(val) = iter.next() {
                roots.push(PathBuf::from(val));
            }
        } else if let Some(val) = arg.strip_prefix("--allowed-root=") {
            roots.push(PathBuf::from(val));
        }
    }
    roots
}

fn build_tools_list() -> Value {
    let tools = vec![
        json!({
            "name": "omni_fs_search",
            "description": "Fast zero-ML local filesystem search within allowed roots (Everything IPC on Windows + parallel fast-walk fallback).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dir": { "type": "string", "description": "Directory path to search (defaults to first allowed root)." },
                    "query": { "type": "string", "description": "Filename search keywords." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 2000, "default": 100 }
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "omni_read_text_snippet",
            "description": "Read a bounded UTF-8 text preview of a file within allowed roots.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Absolute or relative file path inside allowed roots." },
                    "maxBytes": { "type": "integer", "minimum": 64, "maximum": 65536, "default": 4096 }
                },
                "required": ["path"]
            }
        }),
    ];

    json!({ "tools": tools })
}

/// 处理单条 JSON-RPC 2.0 消息；通知消息（无 `id`）返回 `None`（0 字节静默）。
pub fn handle_jsonrpc_message(raw_line: &str, guard: &PathGuard) -> Option<Value> {
    let parsed: Value = match serde_json::from_str(raw_line) {
        Ok(v) => v,
        Err(err) => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": format!("Parse error: {err}") }
            }));
        }
    };

    let id = parsed.get("id").cloned();
    let method = parsed.get("method").and_then(|m| m.as_str()).unwrap_or("");

    // JSON-RPC 2.0 通知消息（无 id 字段，如 notifications/initialized）必须静默，严禁回写任何字节
    let Some(req_id) = id else {
        return None;
    };

    let params = parsed.get("params").cloned().unwrap_or_else(|| json!({}));

    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": SERVER_NAME,
                    "version": SERVER_VERSION
                }
            }
        })),
        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {}
        })),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": build_tools_list()
        })),
        "tools/call" => {
            let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));

            let call_res = dispatch_tool_call(tool_name, &arguments, guard);
            match call_res {
                Ok(payload) => Some(json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "content": [{ "type": "text", "text": payload.to_string() }],
                        "isError": false
                    }
                })),
                Err(msg) => Some(json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "content": [{ "type": "text", "text": msg }],
                        "isError": true
                    }
                })),
            }
        }
        _ => Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {method}")
            }
        })),
    }
}

fn dispatch_tool_call(name: &str, args: &Value, guard: &PathGuard) -> Result<Value, String> {
    match name {
        "omni_fs_search" => {
            let query = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize)
                .unwrap_or(100)
                .clamp(1, 2000);
            let dir_raw = args
                .get("dir")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| guard.default_root().to_string_lossy().to_string());

            let validated_dir = guard.validate(&dir_raw)?;
            let resp = omni_fs_search::search_fs(
                &validated_dir.to_string_lossy(),
                query,
                limit,
            );
            serde_json::to_value(resp).map_err(|e| e.to_string())
        }
        "omni_read_text_snippet" => {
            let raw_path = args
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Missing required parameter 'path'".to_string())?;
            let max_bytes = args
                .get("maxBytes")
                .and_then(|v| v.as_u64())
                .unwrap_or(4096)
                .clamp(64, 65536) as usize;
            let validated = guard.validate(raw_path)?;
            let bytes = std::fs::read(&validated)
                .map_err(|e| format!("Failed to read file: {e}"))?;
            let truncated = bytes.len() > max_bytes;
            let slice = &bytes[..bytes.len().min(max_bytes)];
            let text = String::from_utf8_lossy(slice).to_string();
            Ok(json!({
                "path": validated.to_string_lossy(),
                "bytesRead": slice.len(),
                "truncated": truncated,
                "text": text
            }))
        }
        _ => Err(format!("Unknown tool: {name}")),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // 严格约束：日志与 panic 仅输出至 stderr，绝不污染 stdout JSON-RPC 帧流
    std::panic::set_hook(Box::new(|info| {
        eprintln!("[firefly-omni-mcp] panic: {info}");
    }));
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    let roots = parse_allowed_roots_from_args(std::env::args());
    let guard = PathGuard::new(roots)?;

    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut reader = BufReader::new(stdin).lines();

    while let Some(line) = reader.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(response) = handle_jsonrpc_message(trimmed, &guard) {
            let json_resp = serde_json::to_string(&response)?;
            stdout.write_all(json_resp.as_bytes()).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_initialize_and_silent_notification() {
        let tmp = tempdir().unwrap();
        let guard = PathGuard::new(vec![tmp.path().to_path_buf()]).unwrap();

        let init_req = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
        let resp = handle_jsonrpc_message(init_req, &guard).expect("must reply to initialize");
        assert_eq!(resp["result"]["protocolVersion"], PROTOCOL_VERSION);

        // 通知消息（无 id）必须返回 None（0 字节静默）
        let notif = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        assert!(handle_jsonrpc_message(notif, &guard).is_none());
    }

    #[test]
    fn test_path_guard_blocks_escape_and_allows_root() {
        let allowed = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let inside_file = allowed.path().join("notes.txt");
        let outside_file = outside.path().join("secret.txt");
        fs::write(&inside_file, b"hello mcp").unwrap();
        fs::write(&outside_file, b"top secret").unwrap();

        let guard = PathGuard::new(vec![allowed.path().to_path_buf()]).unwrap();

        // 允许目录内检索与读取
        let search_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "omni_fs_search",
                "arguments": { "dir": allowed.path(), "query": "notes", "limit": 10 }
            }
        });
        let search_resp = handle_jsonrpc_message(&search_req.to_string(), &guard).unwrap();
        assert_eq!(search_resp["result"]["isError"], false);

        // 越权读取目录外文件必须被 PathGuard 拒绝
        let escape_req = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "omni_read_text_snippet",
                "arguments": { "path": outside_file }
            }
        });
        let escape_resp = handle_jsonrpc_message(&escape_req.to_string(), &guard).unwrap();
        assert_eq!(escape_resp["result"]["isError"], true);
    }
}
