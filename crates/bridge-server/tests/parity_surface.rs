//! Parity proof for MCP/tools (matrix section 4) + HTTP constants
//! (section 5); route golden tests live in http.rs unit tests.
use async_trait::async_trait;
use bridge_server::tools::{tool_names, tool_specs, ToolBackend, ToolError};
use bridge_server::{
    build_tool_registry, default_addr, Hooks, McpServer, DEFAULT_BIND, DEFAULT_MODEL,
};
use serde_json::json;
use std::sync::Arc;
struct Echo;
#[async_trait]
impl ToolBackend for Echo {
    async fn call(
        &self,
        name: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, ToolError> {
        Ok(json!({"name": name, "args": args}))
    }
}
#[tokio::test]
async fn sixteen_tools_mcp_frames_and_dispatch() {
    let names = tool_names();
    assert_eq!(names.len(), 16);
    let specs = tool_specs();
    assert_eq!(specs.len(), 16);
    for spec in &specs {
        assert!(
            spec.input_schema.get("type").is_some(),
            "{} schema",
            spec.name
        );
    }
    let registry = build_tool_registry(Arc::new(Echo), Hooks::default());
    assert_eq!(registry.names().len(), 16);
    for name in &names {
        let v = registry
            .call(name, json!({"message": "oi", "id": "1"}))
            .await
            .unwrap();
        assert_eq!(v["name"], json!(name));
    }
    let mcp = McpServer::new(registry);
    let init = mcp
        .handle(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}))
        .await;
    assert_eq!(
        init["result"]["serverInfo"]["name"],
        json!("muse-cli-bridge")
    );
    let list = mcp
        .handle(json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}))
        .await;
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 16);
    let call = mcp.handle(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"muse_status","arguments":{}}})).await;
    assert!(call["result"].is_object(), "{call}");
    let bad = mcp.handle(json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"nope","arguments":{}}})).await;
    assert_eq!(bad["error"]["code"], json!(-32601));
}
#[test]
fn http_contract_constants_loopback() {
    assert_eq!(DEFAULT_BIND, "127.0.0.1:8765");
    assert_eq!(DEFAULT_MODEL, "muse");
    assert!(default_addr().ip().is_loopback());
    assert_eq!(default_addr().port(), 8765);
}
