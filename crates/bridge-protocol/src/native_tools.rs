//! Native tool calling over the daemon's `device_commands` /
//! `client.invoke` protocol — no prompt emulation, no fenced-block
//! parsing on the native path.
//!
//! Protocol shape follows Echiiiro453/muse-gateway (MIT,
//! https://github.com/Echiiiro453/muse-gateway), which reverse
//! engineered the same channel the official Chrome extension uses:
//!
//! 1. `POST /chat/subscribe` (global, capabilities
//!    `delta_stream`+`chat_cancel`) on the conversation's dedicated
//!    connection — prerequisite for registration.
//! 2. `POST /client/register-capabilities` with
//!    `capabilities.device_commands` mapping command ids to
//!    `{description, required, optional, permissions, timeout_ms,
//!    supports_background_execution}`, under a persistent node UUID
//!    per pool slot. Registration *replaces* the map and is bound to
//!    the connection, which is why one conversation owns one
//!    connection: invokes are routed by connection, not session.
//! 3. The model calls a tool natively; the daemon emits a
//!    `client.invoke` event (`{command_id, invoke_id, params_json}`)
//!    on the subscribe stream.
//! 4. The bridge surfaces it as OpenAI `tool_calls` / Anthropic
//!    `tool_use` (the invoke id doubles as the call id), the client
//!    executes locally, and the next request's trailing tool results
//!    are answered with `POST /client/invoke-result`
//!    (`{invoke_id, ok, payload_json}` or `{invoke_id, ok:false,
//!    error}`) on the same connection, continuing the same turn.
//!
//! This module is the pure conversion layer (tool schema ->
//! device_commands, invoke -> tool_call, trailing-result detection,
//! conversation key). Transport/pool live in `noise.rs`. The fenced
//! emulation in `noise.rs` remains only as an explicit fallback when
//! native registration fails or `MUSE_BRIDGE_NATIVE_TOOLS=0`.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

/// device_commands argument type codes (muse-gateway `_TYPE_MAP`):
/// 1=string, 2=integer, 3=number, 4=boolean, 5=object/array.
/// `number` must not collapse to integer or the model truncates
/// float arguments.
fn type_code(raw: &str) -> u64 {
    match raw {
        "integer" => 2,
        "number" => 3,
        "boolean" => 4,
        "object" | "array" => 5,
        _ => 1,
    }
}

/// Sanitize a tool name into a command id: keep `[A-Za-z0-9._:-]`,
/// replace the rest with `_`, trim edge punctuation, cap at 128.
pub fn command_id(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c| matches!(c, '.' | '_' | '-'));
    let base = if trimmed.is_empty() { "tool" } else { trimmed };
    base.chars().take(128).collect()
}

/// Normalize one tool definition from either surface:
/// OpenAI `{type:function, function:{name,description,parameters}}`,
/// Anthropic `{name,description,input_schema}`, or a bare
/// `{name,description,parameters}`.
fn normalized_tool(tool: &Value) -> Option<(String, String, Value)> {
    let function = tool.get("function").filter(|f| f.is_object());
    let source = function.unwrap_or(tool);
    let name = source.get("name").and_then(Value::as_str)?.trim();
    if name.is_empty() {
        return None;
    }
    let description = source
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let parameters = source
        .get("parameters")
        .or_else(|| source.get("input_schema"))
        .cloned()
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    Some((name.to_string(), description, parameters))
}

fn resolve_schema(spec: &Value, defs: &Map<String, Value>, depth: usize) -> Value {
    if depth >= 5 || !spec.is_object() {
        return spec.clone();
    }
    if let Some(reference) = spec.get("$ref").and_then(Value::as_str) {
        if let Some(name) = reference
            .strip_prefix("#/$defs/")
            .or_else(|| reference.strip_prefix("#/definitions/"))
        {
            if let Some(target) = defs.get(name) {
                let mut merged = resolve_schema(target, defs, depth + 1);
                if let (Some(dst), Some(src)) = (merged.as_object_mut(), spec.as_object()) {
                    for (k, v) in src {
                        if k != "$ref" {
                            dst.insert(k.clone(), v.clone());
                        }
                    }
                }
                return merged;
            }
        }
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(alts) = spec.get(key).and_then(Value::as_array) {
            if let Some(first) = alts.iter().find(|a| a.is_object()) {
                let mut merged = resolve_schema(first, defs, depth + 1);
                if let (Some(dst), Some(src)) = (merged.as_object_mut(), spec.as_object()) {
                    for (k, v) in src {
                        if k != key && !dst.contains_key(k) {
                            dst.insert(k.clone(), v.clone());
                        }
                    }
                }
                return merged;
            }
        }
    }
    spec.clone()
}

/// One tool -> device_commands schema. The description embeds the
/// argument list because it is the main text the model reads; the
/// full JSON schema of nested object/array arguments is appended so
/// structure the flat type codes cannot express is not lost.
fn command_schema(description: &str, parameters: &Value) -> Value {
    let defs = parameters
        .get("$defs")
        .or_else(|| parameters.get("definitions"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let props = parameters
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let required_names: Vec<String> = match parameters.get("required") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        Some(Value::String(single)) => vec![single.clone()],
        _ => Vec::new(),
    };
    let mut required = Map::new();
    let mut optional = Map::new();
    let mut arg_docs: Vec<String> = Vec::new();
    for (name, spec) in &props {
        let spec = resolve_schema(spec, &defs, 0);
        let raw_type = match spec.get("type") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(alts)) => alts
                .iter()
                .filter_map(Value::as_str)
                .find(|t| *t != "null")
                .unwrap_or("string")
                .to_string(),
            _ => "string".to_string(),
        };
        let arg_description = spec
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(500)
            .collect::<String>();
        let enum_values = spec
            .get("enum")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let arg = json!({
            "type": type_code(&raw_type),
            "description": arg_description,
            "enum_values": enum_values,
        });
        let is_required = required_names.iter().any(|r| r == name);
        if is_required {
            required.insert(name.clone(), arg);
        } else {
            optional.insert(name.clone(), arg);
        }
        let tag = if is_required { "required" } else { "optional" };
        let mut doc = format!("- {name} ({raw_type}, {tag}): {arg_description}");
        if matches!(raw_type.as_str(), "object" | "array") {
            doc.push_str(&format!(" schema={spec}"));
        }
        arg_docs.push(doc);
    }
    let mut desc = if description.trim().is_empty() {
        "(no description)".to_string()
    } else {
        description.to_string()
    };
    if !arg_docs.is_empty() {
        desc.push_str("\nArguments:\n");
        desc.push_str(&arg_docs.join("\n"));
    }
    json!({
        "description": desc.chars().take(4000).collect::<String>(),
        "required": Value::Object(required),
        "optional": Value::Object(optional),
        "timeout_ms": 300_000,
    })
}

/// Tools -> `{command_id: schema}` plus the reverse name map.
/// Collisions after sanitization keep the first tool and are
/// reported in the returned collision list, never silently merged.
/// (commands, command_id -> original name, collisions)
pub type Commands = (Map<String, Value>, Vec<(String, String)>, Vec<String>);

pub fn commands_from_tools(tools: &[Value]) -> Commands {
    let mut commands = Map::new();
    let mut names: Vec<(String, String)> = Vec::new();
    let mut collisions = Vec::new();
    for tool in tools {
        let Some((name, description, parameters)) = normalized_tool(tool) else {
            continue;
        };
        let cid = command_id(&name);
        if commands.contains_key(&cid) {
            collisions.push(name);
            continue;
        }
        commands.insert(cid.clone(), command_schema(&description, &parameters));
        names.push((cid, name));
    }
    (commands, names, collisions)
}

/// `POST /client/register-capabilities` body (device_commands form).
pub fn register_capabilities_body(
    node_id: &str,
    display_name: &str,
    commands: &Map<String, Value>,
) -> Value {
    let mut dev = Map::new();
    for (cid, schema) in commands {
        dev.insert(
            cid.clone(),
            json!({
                "description": schema.get("description").cloned().unwrap_or_else(|| json!("")),
                "required": schema.get("required").cloned().unwrap_or_else(|| json!({})),
                "optional": schema.get("optional").cloned().unwrap_or_else(|| json!({})),
                "permissions": [],
                "timeout_ms": schema.get("timeout_ms").cloned().unwrap_or_else(|| json!(300_000)),
                "supports_background_execution": true,
            }),
        );
    }
    json!({
        "client_id": node_id,
        "platform": "web",
        "display_name": display_name,
        "version": "0.0.0",
        "capabilities": {
            "data_sources": {},
            "device_commands": Value::Object(dev),
            "hatch_app_commands": {},
        },
    })
}

/// `POST /client/invoke-result` body. `payload` is the tool result
/// text (JSON text passes through as-is so structured results stay
/// structured). Errors carry a stable code, never local detail.
pub fn invoke_result_body(
    invoke_id: &str,
    payload: Option<&str>,
    error: Option<(&str, &str)>,
) -> Value {
    match (payload, error) {
        (Some(text), None) => json!({
            "invoke_id": invoke_id,
            "ok": true,
            "payload_json": text,
        }),
        (_, Some((code, message))) => json!({
            "invoke_id": invoke_id,
            "ok": false,
            "error": {"code": code, "message": message},
        }),
        (None, None) => json!({
            "invoke_id": invoke_id,
            "ok": false,
            "error": {
                "code": "result_unknown",
                "message": "result not obtained; it may have executed, verify state before repeating a write",
            },
        }),
    }
}

/// A parsed `client.invoke` event payload.
#[derive(Debug, Clone, PartialEq)]
pub struct NativeInvoke {
    pub invoke_id: String,
    pub command_id: String,
    /// Arguments as a JSON string (OpenAI `function.arguments` shape).
    pub arguments: String,
    pub session_id: Option<String>,
}

/// Parse a subscribe record; `Some` only for `client.invoke` events
/// carrying both ids. `params_json` may be a JSON string, an object,
/// or absent.
pub fn parse_invoke(record: &Value) -> Option<NativeInvoke> {
    if record.get("event").and_then(Value::as_str) != Some("client.invoke") {
        return None;
    }
    let payload = record.get("payload").unwrap_or(record);
    let invoke_id = payload.get("invoke_id").and_then(Value::as_str)?.trim();
    let command = payload
        .get("command_id")
        .or_else(|| payload.get("command"))
        .and_then(Value::as_str)?
        .trim();
    if invoke_id.is_empty() || command.is_empty() {
        return None;
    }
    let arguments = match payload.get("params_json").or_else(|| payload.get("params")) {
        Some(Value::String(raw)) => {
            let raw = raw.trim();
            if raw.is_empty() {
                "{}".to_string()
            } else if serde_json::from_str::<Value>(raw).is_ok() {
                raw.to_string()
            } else {
                json!({ "value": raw }).to_string()
            }
        }
        Some(other) => other.to_string(),
        None => "{}".to_string(),
    };
    Some(NativeInvoke {
        invoke_id: invoke_id.to_string(),
        command_id: command.to_string(),
        arguments,
        session_id: payload
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// Native invoke -> OpenAI-shaped tool_call chunk item. The invoke
/// id is the call id, so the client's tool result correlates
/// directly with the pending daemon invocation.
pub fn invoke_to_tool_call(invoke: &NativeInvoke, original_name: &str) -> Value {
    json!({
        "id": invoke.invoke_id,
        "type": "function",
        "function": {"name": original_name, "arguments": invoke.arguments},
    })
}

fn content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| match part {
                Value::String(s) => Some(s.clone()),
                Value::Object(obj) => obj.get("text").and_then(Value::as_str).map(str::to_string),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

fn is_synthetic_text(text: &str) -> bool {
    let text = text.trim();
    text.is_empty()
        || [
            "<system-reminder",
            "<system-update",
            "<background-result",
            "<task-notification",
        ]
        .iter()
        .any(|tag| text.starts_with(tag))
}

/// Trailing tool results at the end of the history, as
/// `(call_id, result_text)` in original order. Covers OpenAI
/// `role:"tool"` messages and Anthropic `tool_result` blocks.
/// Synthetic harness injections after the results are skipped; a
/// real user message mixed in stops extraction (the flattened
/// history path then preserves that speech instead of dropping it).
pub fn trailing_tool_results(messages: &[Value]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for message in messages.iter().rev() {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "tool" {
            if let Some(id) = message.get("tool_call_id").and_then(Value::as_str) {
                if !id.is_empty() {
                    out.push((id.to_string(), content_text(message.get("content"))));
                    continue;
                }
            }
            break;
        }
        if role != "user" {
            break;
        }
        // Anthropic: user message of tool_result blocks.
        if let Some(blocks) = message.get("content").and_then(Value::as_array) {
            let mut results: Vec<(String, String)> = Vec::new();
            let mut real_speech = false;
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("tool_result") => {
                        if let Some(id) = block.get("tool_use_id").and_then(Value::as_str) {
                            if !id.is_empty() {
                                results.push((id.to_string(), content_text(block.get("content"))));
                            }
                        }
                    }
                    Some("text")
                        if is_synthetic_text(
                            block.get("text").and_then(Value::as_str).unwrap_or(""),
                        ) => {}
                    _ => real_speech = true,
                }
            }
            if !results.is_empty() && !real_speech {
                out.extend(results.into_iter().rev());
                continue;
            }
            if !results.is_empty() {
                break;
            }
        }
        // Synthetic user/system injections after results are skipped;
        // anything else is real speech and ends the scan.
        let text = content_text(message.get("content"));
        if is_synthetic_text(&text) {
            continue;
        }
        break;
    }
    out.reverse();
    out
}

fn message_text(message: &Value) -> String {
    content_text(message.get("content"))
}

/// Stable conversation key: sha256(user + system + first user
/// message)[:24], muse-gateway style. Clients resend full history
/// each turn, so the prefix is stable inside one conversation and
/// distinct between parallel ones (including subagents). The HTTP
/// layer scopes `user` with the client key id, so two keys with the
/// same `user` never share a conversation.
pub fn conversation_key(messages: &[Value], user: Option<&str>) -> String {
    let system: Vec<String> = messages
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("system"))
        .map(|m| message_text(m).trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let first_user = messages
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .map(|m| message_text(m).trim().to_string())
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    let seed = format!(
        "{}\n---\n{}\n---\n{}",
        user.unwrap_or_default(),
        system.join("\n"),
        first_user
    );
    let digest = Sha256::digest(seed.as_bytes());
    digest[..12].iter().map(|b| format!("{b:02x}")).collect()
}

/// Hash of the registered command map, to skip re-registration when
/// neither the toolset nor the connection generation changed.
pub fn commands_fingerprint(commands: &Map<String, Value>) -> String {
    let text = Value::Object(commands.clone()).to_string();
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn openai_tool() -> Value {
        json!({"type": "function", "function": {
            "name": "click",
            "description": "Click a point",
            "parameters": {"type": "object",
                "properties": {
                    "x": {"type": "number", "description": "0..1"},
                    "count": {"type": "integer"},
                    "target": {"type": "object", "properties": {"label": {"type": "string"}}},
                    "mode": {"type": ["string", "null"], "enum": ["a", "b"]}
                },
                "required": ["x"]}
        }})
    }

    #[test]
    fn commands_from_openai_and_anthropic_tools() {
        let anthropic = json!({"name": "fs.read", "description": "Read",
            "input_schema": {"type": "object",
                "properties": {"path": {"type": "string"}}, "required": ["path"]}});
        let (commands, names, collisions) = commands_from_tools(&[openai_tool(), anthropic]);
        assert!(collisions.is_empty());
        assert_eq!(names.len(), 2);
        let click = &commands["click"];
        // number stays 3 (not integer 2), object is 5.
        assert_eq!(click["required"]["x"]["type"], 3);
        assert_eq!(click["optional"]["count"]["type"], 2);
        assert_eq!(click["optional"]["target"]["type"], 5);
        assert_eq!(click["optional"]["mode"]["enum_values"], json!(["a", "b"]));
        assert!(click["description"]
            .as_str()
            .unwrap()
            .contains("Arguments:"));
        assert_eq!(commands["fs.read"]["required"]["path"]["type"], 1);
        let body = register_capabilities_body("node-1", "bridge #1", &commands);
        assert_eq!(body["client_id"], "node-1");
        assert_eq!(
            body["capabilities"]["device_commands"]["click"]["supports_background_execution"],
            true
        );
        assert_eq!(
            body["capabilities"]["device_commands"]["click"]["permissions"],
            json!([])
        );
    }

    #[test]
    fn command_id_sanitizes_and_collisions_keep_first() {
        assert_eq!(command_id("a b/c"), "a_b_c");
        assert_eq!(command_id("..."), "tool");
        let a = json!({"name": "a b", "parameters": {"type": "object", "properties": {}}});
        let b = json!({"name": "a/b", "parameters": {"type": "object", "properties": {}}});
        let (commands, names, collisions) = commands_from_tools(&[a, b]);
        assert_eq!(commands.len(), 1);
        assert_eq!(names[0].1, "a b");
        assert_eq!(collisions, vec!["a/b".to_string()]);
    }

    #[test]
    fn parse_invoke_and_tool_call_shape() {
        let record = json!({"type": "event", "event": "client.invoke",
            "payload": {"command_id": "click", "invoke_id": "inv-1",
                        "params_json": "{\"x\":0.5}", "session_id": "s1"}});
        let invoke = parse_invoke(&record).unwrap();
        assert_eq!(invoke.arguments, "{\"x\":0.5}");
        let call = invoke_to_tool_call(&invoke, "click");
        assert_eq!(call["id"], "inv-1");
        assert_eq!(call["function"]["name"], "click");
        assert!(parse_invoke(&json!({"event": "delta.text_append", "payload": {}})).is_none());
        let obj_params = json!({"event": "client.invoke",
            "payload": {"command_id": "c", "invoke_id": "i", "params_json": {"a": 1}}});
        assert_eq!(parse_invoke(&obj_params).unwrap().arguments, "{\"a\":1}");
    }

    #[test]
    fn trailing_results_openai_anthropic_and_synthetic_skip() {
        let openai = vec![
            json!({"role": "user", "content": "go"}),
            json!({"role": "assistant", "content": null,
                   "tool_calls": [{"id": "inv-1", "type": "function",
                                   "function": {"name": "click", "arguments": "{}"}}]}),
            json!({"role": "tool", "tool_call_id": "inv-1", "content": "done"}),
            json!({"role": "user", "content": "<system-reminder>hi</system-reminder>"}),
        ];
        assert_eq!(
            trailing_tool_results(&openai),
            vec![("inv-1".to_string(), "done".to_string())]
        );
        let anthropic = vec![
            json!({"role": "user", "content": "go"}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "inv-2",
                 "content": [{"type": "text", "text": "ok"}]}]}),
        ];
        assert_eq!(
            trailing_tool_results(&anthropic),
            vec![("inv-2".to_string(), "ok".to_string())]
        );
        // Real speech after a result stops extraction.
        let mixed = vec![
            json!({"role": "tool", "tool_call_id": "inv-1", "content": "done"}),
            json!({"role": "user", "content": "and also this"}),
        ];
        assert!(trailing_tool_results(&mixed).is_empty());
    }

    #[test]
    fn conversation_key_stable_and_user_scoped() {
        let msgs = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "first"}),
            json!({"role": "assistant", "content": "hi"}),
            json!({"role": "user", "content": "second"}),
        ];
        let a = conversation_key(&msgs, Some("key:key_1:alice"));
        assert_eq!(a.len(), 24);
        assert_eq!(a, conversation_key(&msgs[..2], Some("key:key_1:alice")));
        assert_ne!(a, conversation_key(&msgs, Some("key:key_2:alice")));
        assert_ne!(a, conversation_key(&msgs, None));
    }

    #[test]
    fn invoke_result_bodies() {
        assert_eq!(
            invoke_result_body("i1", Some("{\"ok\":true}"), None),
            json!({"invoke_id": "i1", "ok": true, "payload_json": "{\"ok\":true}"})
        );
        let err = invoke_result_body("i1", None, Some(("unknown_command", "no")));
        assert_eq!(err["ok"], false);
        assert_eq!(err["error"]["code"], "unknown_command");
        assert_eq!(
            invoke_result_body("i1", None, None)["error"]["code"],
            "result_unknown"
        );
    }
}
