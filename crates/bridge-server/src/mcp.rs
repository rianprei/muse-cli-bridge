//! MCP stdio adapter: JSON-RPC tool dispatcher (parity: `adapters/mcp.py`
//! plus the stdio framing rules from `cli.py::_mcp_serve`).
//!
//! One JSON-RPC frame per stdin line, one per stdout line. Notifications
//! produce no response frame; frames not labelled `"jsonrpc": "2.0"` are
//! rejected with `-32600` and never echoed back (they may hold a secret).

use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::tools::{build_tool_registry, Hooks, ToolBackend, ToolError, ToolRegistry};

pub const PROTOCOL_VERSION: &str = "2025-06-18";
pub const SERVER_NAME: &str = "muse-cli-bridge";
pub const SERVER_VERSION: &str = "0.1.0";

pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;

fn ok(request_id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": request_id, "result": result})
}

fn error(request_id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": request_id, "error": {"code": code, "message": message}})
}

fn text_response(text: String, is_error: bool) -> Value {
    let mut result = json!({"content": [{"type": "text", "text": text}]});
    if is_error {
        result["isError"] = json!(true);
    }
    result
}

fn as_text(value: Value) -> String {
    match value {
        Value::String(s) => s,
        other => other.to_string(),
    }
}

pub struct McpServer {
    registry: ToolRegistry,
}

impl McpServer {
    pub fn new(registry: ToolRegistry) -> Self {
        Self { registry }
    }

    pub fn with_backend(backend: Arc<dyn ToolBackend>, hooks: Hooks) -> Self {
        Self::new(build_tool_registry(backend, hooks))
    }

    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    /// Handle one decoded JSON-RPC frame. Returns `{}` for notifications
    /// (the stdio loop skips empty frames) and `-32600` for frames that are
    /// not objects, not labelled `jsonrpc: "2.0"`, or lack a string method.
    pub async fn handle(&self, frame: Value) -> Value {
        let request_id = frame.get("id").cloned().unwrap_or(Value::Null);
        if !frame.is_object() || frame.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return error(request_id, INVALID_REQUEST, "Invalid Request");
        }
        let method = match frame.get("method").and_then(Value::as_str) {
            Some(m) => m.to_string(),
            None => return error(request_id, INVALID_REQUEST, "Invalid Request"),
        };
        let params = frame
            .get("params")
            .filter(|p| p.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));

        match method.as_str() {
            "initialize" => ok(
                request_id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
                }),
            ),
            // Notifications are deliberately answerless.
            "notifications/initialized" | "initialized" => json!({}),
            "ping" => ok(request_id, json!({})),
            "tools/list" => ok(
                request_id,
                json!({"tools": self.registry.list().iter().map(|t| t.to_mcp()).collect::<Vec<_>>()}),
            ),
            "tools/call" => {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let name = match name {
                    Some(n) if self.registry.names().contains(&n.as_str()) => n,
                    other => {
                        let shown = other.as_deref().unwrap_or("None");
                        return error(
                            request_id,
                            METHOD_NOT_FOUND,
                            &format!("Unknown tool: {shown}"),
                        );
                    }
                };
                let arguments = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let arguments = if arguments.is_null() {
                    json!({})
                } else {
                    arguments
                };
                if !arguments.is_object() {
                    return error(request_id, INVALID_PARAMS, "arguments must be an object");
                }
                match self.registry.call(&name, arguments).await {
                    Ok(value) => ok(request_id, text_response(as_text(value), false)),
                    Err(ToolError::InvalidParams(msg)) => error(request_id, INVALID_PARAMS, msg),
                    Err(ToolError::Fixed(msg)) => {
                        ok(request_id, text_response(msg.to_string(), true))
                    }
                    Err(ToolError::Engine(e)) => ok(
                        request_id,
                        text_response(e.safe_message_mcp().to_string(), true),
                    ),
                    Err(_) => ok(request_id, text_response("internal error".into(), true)),
                }
            }
            _ => error(
                request_id,
                METHOD_NOT_FOUND,
                &format!("Method not found: {method}"),
            ),
        }
    }

    /// Handle one stdio line. `None` means: write nothing (blank line or
    /// notification). Invalid JSON / mislabelled frames get `-32600`.
    pub async fn handle_line(&self, line: &str) -> Option<String> {
        let line = line.trim();
        if line.is_empty() {
            return None;
        }
        let frame: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                return Some(error(Value::Null, INVALID_REQUEST, "Invalid Request").to_string())
            }
        };
        let response = self.handle(frame).await;
        if response.as_object().map(|o| o.is_empty()).unwrap_or(false) {
            None
        } else {
            Some(response.to_string())
        }
    }
}

/// Newline-delimited JSON-RPC over stdin/stdout (one frame per line).
pub async fn serve_mcp_stdio(server: &McpServer) -> std::io::Result<()> {
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    let mut stdout = tokio::io::stdout();
    while let Some(line) = lines.next_line().await? {
        if let Some(response) = server.handle_line(&line).await {
            stdout.write_all(response.as_bytes()).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::MuseBackend;
    use crate::tools::tool_names;
    use crate::types::FakeEngine;
    use crate::workflow::{EventLog, LocalWorkflow};

    fn server() -> McpServer {
        let engine = Arc::new(FakeEngine::text("hello from fake"));
        let backend = MuseBackend::new()
            .with_engine(engine.clone())
            .with_engines(vec![("fake".into(), engine)]);
        McpServer::with_backend(Arc::new(backend), Hooks::empty())
    }

    async fn call(server: &McpServer, frame: Value) -> Value {
        let line = server
            .handle_line(&frame.to_string())
            .await
            .expect("response frame");
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn golden_initialize_ping_tools_list() {
        let server = server();
        let init = call(
            &server,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        )
        .await;
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(
            init["result"]["serverInfo"],
            json!({"name":"muse-cli-bridge","version":"0.1.0"})
        );
        assert_eq!(
            init["result"]["capabilities"],
            json!({"tools":{"listChanged":false}})
        );
        let ping = call(&server, json!({"jsonrpc":"2.0","id":2,"method":"ping"})).await;
        assert_eq!(ping, json!({"jsonrpc":"2.0","id":2,"result":{}}));
        let list = call(
            &server,
            json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}),
        )
        .await;
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 16);
        let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, tool_names());
        assert_eq!(tools[1]["inputSchema"]["required"], json!(["message"]));
    }

    #[tokio::test]
    async fn golden_tools_call_chat_and_status() {
        let server = server();
        let chat = call(&server, json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"muse_chat","arguments":{"message":"hi"}}})).await;
        assert_eq!(chat["result"]["content"][0]["text"], "hello from fake");
        assert!(chat["result"].get("isError").is_none());
        let status = call(&server, json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"muse_status","arguments":{}}})).await;
        assert_eq!(status["result"]["content"][0]["text"], "fake: ok");
        let doctor = call(
            &server,
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"muse_doctor"}}),
        )
        .await;
        let text = doctor["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("credential official: unknown"));
    }

    #[tokio::test]
    async fn invalid_frames_are_minus_32600() {
        let server = server();
        for line in [
            "not json",
            "[]",
            "{\"id\":1,\"method\":\"ping\"}",
            "{\"jsonrpc\":\"1.0\",\"id\":1,\"method\":\"ping\"}",
            "{\"jsonrpc\":\"2.0\",\"id\":1}",
        ] {
            let out = server.handle_line(line).await.expect("error frame");
            let frame: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(frame["error"]["code"], -32600, "{line}");
            assert_eq!(frame["error"]["message"], "Invalid Request");
        }
        assert!(server.handle_line("").await.is_none());
        assert!(server
            .handle_line("{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}")
            .await
            .is_none());
    }

    #[tokio::test]
    async fn unknown_tool_method_and_bad_params_codes() {
        let server = server();
        let unknown_tool = call(&server, json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"nope","arguments":{}}})).await;
        assert_eq!(unknown_tool["error"]["code"], -32601);
        assert_eq!(unknown_tool["error"]["message"], "Unknown tool: nope");
        let unknown_method = call(&server, json!({"jsonrpc":"2.0","id":2,"method":"bogus"})).await;
        assert_eq!(unknown_method["error"]["code"], -32601);
        let bad_args = call(&server, json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"muse_chat","arguments":[]}})).await;
        assert_eq!(bad_args["error"]["code"], -32602);
        let bad_params = call(&server, json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"muse_chat","arguments":{}}})).await;
        assert_eq!(bad_params["error"]["code"], -32602);
        assert_eq!(
            bad_params["error"]["message"],
            "message must be a non-empty string"
        );
    }

    #[tokio::test]
    async fn workflow_unavailable_and_raw_unavailable_are_fixed_iserror() {
        let server = server();
        let plan = call(&server, json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"muse_plan","arguments":{"prompt":"x"}}})).await;
        assert_eq!(plan["result"]["isError"], true);
        assert_eq!(plan["result"]["content"][0]["text"], "workflow unavailable");
        let raw = call(&server, json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"muse_raw","arguments":{"method":"chat.history"}}})).await;
        assert_eq!(raw["result"]["content"][0]["text"], "bridge unavailable");
    }

    #[tokio::test]
    async fn workflow_and_replay_tools_with_injected_collaborators() {
        let dir =
            std::env::temp_dir().join(format!("bridge-server-test-{}-mcp-wf", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = Arc::new(EventLog::new(dir.join("events.jsonl")));
        let engine = Arc::new(FakeEngine::text("planned"));
        let workflow = Arc::new(LocalWorkflow::new(engine.clone(), log.clone()));
        let backend = MuseBackend::new()
            .with_engine(engine)
            .with_workflow(workflow)
            .with_event_log(log);
        let server = McpServer::with_backend(Arc::new(backend), Hooks::empty());
        let plan = call(&server, json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"muse_plan","arguments":{"prompt":"ship it"}}})).await;
        assert_eq!(plan["result"]["content"][0]["text"], "planned");
        let replay = call(&server, json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"muse_replay","arguments":{"after_seq":0}}})).await;
        let text = replay["result"]["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["events"].as_array().unwrap().len(), 2);
        let bad_replay = call(&server, json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"muse_replay","arguments":{"after_seq":-1}}})).await;
        assert_eq!(bad_replay["error"]["code"], -32602);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[tokio::test]
    async fn golden_initialize_exact_frame_and_string_id() {
        let server = server();
        let init = call(
            &server,
            json!({"jsonrpc":"2.0","id":"req-1","method":"initialize","params":{"protocolVersion":"2025-06-18"}}),
        )
        .await;
        assert_eq!(
            init,
            json!({
                "jsonrpc": "2.0",
                "id": "req-1",
                "result": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "muse-cli-bridge", "version": "0.1.0"}
                }
            })
        );
        // Both notification spellings are answerless.
        for method in ["notifications/initialized", "initialized"] {
            let line = format!("{{\"jsonrpc\":\"2.0\",\"method\":\"{method}\"}}");
            assert!(server.handle_line(&line).await.is_none(), "{method}");
        }
        // tools/list is byte-equal to the canonical specs (single source).
        let list = call(
            &server,
            json!({"jsonrpc":"2.0","id":9,"method":"tools/list"}),
        )
        .await;
        let expected: Vec<Value> = crate::tools::tool_specs()
            .iter()
            .map(crate::tools::ToolSpec::to_mcp)
            .collect();
        assert_eq!(list["result"]["tools"], Value::Array(expected));
    }

    #[tokio::test]
    async fn tools_call_dispatches_every_canonical_name() {
        // Echo backend: proves MCP routing for all 16 names; the real
        // backend semantics are covered in backend::tests.
        struct Echo;
        #[async_trait::async_trait]
        impl crate::tools::ToolBackend for Echo {
            async fn call(
                &self,
                name: &str,
                args: Value,
            ) -> Result<Value, crate::tools::ToolError> {
                Ok(json!({"name": name, "args": args}))
            }
        }
        let server = McpServer::with_backend(Arc::new(Echo), Hooks::empty());
        for (i, name) in tool_names().iter().enumerate() {
            let frame = call(
                &server,
                json!({"jsonrpc":"2.0","id":i,"method":"tools/call","params":{"name":name,"arguments":{"k":1}}}),
            )
            .await;
            assert_eq!(frame["id"], json!(i), "{name}");
            assert!(frame["result"].get("isError").is_none(), "{name}");
            let text = frame["result"]["content"][0]["text"].as_str().unwrap();
            let parsed: Value = serde_json::from_str(text).unwrap();
            assert_eq!(parsed, json!({"name": name, "args": {"k": 1}}), "{name}");
        }
        // Null arguments coerce to {} (Python parity).
        let frame = call(
            &server,
            json!({"jsonrpc":"2.0","id":99,"method":"tools/call","params":{"name":"muse_status","arguments":null}}),
        )
        .await;
        assert!(frame["result"].get("isError").is_none());
    }
}
