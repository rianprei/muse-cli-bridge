use bridge_acp_inbox::acp::{AcpServer, DelegatingHandler, EchoHandler, PromptCtx, PromptHandler};
use bridge_acp_inbox::inbox::Inbox;
use serde_json::Value;
use std::io::Cursor;
use std::sync::Arc;

fn drive(handler: Box<dyn PromptHandler>, input: &str) -> Vec<Value> {
    let mut out: Vec<u8> = Vec::new();
    let mut server = AcpServer::new(Cursor::new(input.as_bytes().to_vec()), &mut out, handler);
    server.run();
    String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn cwd() -> String {
    std::env::temp_dir().to_string_lossy().into_owned()
}

#[test]
fn initialize_new_prompt_cancel_flow() {
    let input = format!(
        concat!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{\"protocolVersion\":1,\"clientCapabilities\":{{}}}}}}\n",
            "{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/new\",\"params\":{{\"cwd\":\"{cwd}\",\"mcpServers\":[]}}}}\n",
        ),
        cwd = cwd()
    );
    let frames = drive(Box::new(EchoHandler), &input);
    assert_eq!(frames[0]["result"]["protocolVersion"], 1);
    assert_eq!(
        frames[0]["result"]["agentCapabilities"]["loadSession"],
        false
    );
    let frames = drive(Box::new(EchoHandler), &input);
    let sid = frames[1]["result"]["sessionId"].as_str().unwrap();
    // NOTE: ids embed pid+counter, deterministic within this process run
    // only per server instance (counter restarts), so replay works.
    let input3 = format!(
        concat!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{\"protocolVersion\":1}}}}\n",
            "{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/new\",\"params\":{{\"cwd\":\"{cwd}\",\"mcpServers\":[]}}}}\n",
            "{{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/prompt\",\"params\":{{\"sessionId\":\"{sid}\",\"prompt\":[{{\"type\":\"text\",\"text\":\"oi\"}}]}}}}\n",
            "{{\"jsonrpc\":\"2.0\",\"method\":\"session/cancel\",\"params\":{{\"sessionId\":\"{sid}\"}}}}\n",
            "{{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"session/prompt\",\"params\":{{\"sessionId\":\"{sid}\",\"prompt\":[{{\"type\":\"text\",\"text\":\"de novo\"}}]}}}}\n",
            "{{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"session/load\",\"params\":{{\"sessionId\":\"{sid}\",\"cwd\":\"{cwd}\",\"mcpServers\":[]}}}}\n",
            "{{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"nope\",\"params\":{{}}}}\n",
            "not json\n",
        ),
        cwd = cwd(),
        sid = sid
    );
    let f = drive(Box::new(EchoHandler), &input3);
    // update chunk then end_turn
    assert_eq!(f[2]["method"], "session/update");
    assert!(f[2]["params"]["update"]["content"]["text"]
        .as_str()
        .unwrap()
        .contains("echo"));
    assert_eq!(f[3]["result"]["stopReason"], "end_turn");
    // cancelled turn: no chunk, stopReason cancelled
    assert_eq!(f[4]["result"]["stopReason"], "cancelled");
    assert_eq!(f[5]["error"]["code"], -32601); // session/load
    assert_eq!(f[6]["error"]["code"], -32601); // unknown method
    assert_eq!(f[7]["error"]["code"], -32700); // parse error
}

struct WriteHandler;
impl PromptHandler for WriteHandler {
    fn prompt(&mut self, ctx: &mut PromptCtx, text: &str) -> Result<String, String> {
        // text = filename to write inside cwd, gated by permission mode.
        match ctx.write_file(text.trim(), "conteudo") {
            Ok(()) => Ok("written".into()),
            Err(e) => Ok(format!("denied: {e}")),
        }
    }
}

#[test]
fn permission_ask_roundtrip_and_read_only_mode() {
    let dir = std::env::temp_dir().join(format!("bridge-acp-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cwd = dir.to_string_lossy().into_owned();

    // Discover session id first (deterministic per instance).
    let probe = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{\"protocolVersion\":1}}}}\n{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/new\",\"params\":{{\"cwd\":\"{cwd}\",\"mcpServers\":[]}}}}\n"
    );
    let sid = drive(Box::new(WriteHandler), &probe)[1]["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    // Ask mode: editor approves via session/request_permission response.
    let input = format!(
        concat!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{\"protocolVersion\":1}}}}\n",
            "{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/new\",\"params\":{{\"cwd\":\"{cwd}\",\"mcpServers\":[]}}}}\n",
            "{{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/prompt\",\"params\":{{\"sessionId\":\"{sid}\",\"prompt\":[{{\"type\":\"text\",\"text\":\"out.txt\"}}]}}}}\n",
            "{{\"jsonrpc\":\"2.0\",\"id\":\"perm-1\",\"result\":{{\"outcome\":{{\"outcome\":\"selected\",\"optionId\":\"allow_once\"}}}}}}\n",
            "{{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"session/set_mode\",\"params\":{{\"sessionId\":\"{sid}\",\"modeId\":\"read-only\"}}}}\n",
            "{{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"session/prompt\",\"params\":{{\"sessionId\":\"{sid}\",\"prompt\":[{{\"type\":\"text\",\"text\":\"out2.txt\"}}]}}}}\n",
        ),
        cwd = cwd,
        sid = sid
    );
    let f = drive(Box::new(WriteHandler), &input);
    assert_eq!(f[2]["method"], "session/request_permission");
    assert_eq!(f[2]["params"]["toolCall"]["kind"], "edit");
    assert_eq!(
        std::fs::read_to_string(dir.join("out.txt")).unwrap(),
        "conteudo"
    );
    // read-only: denied without asking, file absent
    let last_chunk = f
        .iter()
        .rev()
        .find(|v| v["method"] == "session/update")
        .unwrap();
    assert!(last_chunk["params"]["update"]["content"]["text"]
        .as_str()
        .unwrap()
        .contains("read-only"));
    assert!(!dir.join("out2.txt").exists());
}

#[test]
fn delegate_prompt_enqueues_idempotently() {
    let dir = std::env::temp_dir().join(format!("bridge-acp-delegate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let inbox = Arc::new(Inbox::open(dir.join("inbox.json")).unwrap());
    let handler = || {
        Box::new(DelegatingHandler {
            inner: Box::new(EchoHandler),
            inbox: inbox.clone(),
            self_agent: "bridge".into(),
        }) as Box<dyn PromptHandler>
    };
    let probe = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{\"protocolVersion\":1}}}}\n{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/new\",\"params\":{{\"cwd\":\"{}\",\"mcpServers\":[]}}}}\n",
        cwd()
    );
    let sid = drive(handler(), &probe)[1]["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let prompt = |id: u64| {
        format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"session/prompt\",\"params\":{{\"sessionId\":\"{sid}\",\"prompt\":[{{\"type\":\"text\",\"text\":\"delegate worker task-1: faz o relatorio\"}}]}}}}\n"
        )
    };
    let input = format!("{probe}{}{}", prompt(3), prompt(4));
    let f = drive(handler(), &input);
    let chunks: Vec<&str> = f
        .iter()
        .filter(|v| v["method"] == "session/update")
        .map(|v| v["params"]["update"]["content"]["text"].as_str().unwrap())
        .collect();
    assert!(chunks[0].contains("deduplicated: false"), "{chunks:?}");
    assert!(chunks[1].contains("deduplicated: true"), "{chunks:?}");
    assert_eq!(inbox.stats().pending, 1);
    let claims = inbox.claim("worker", 60, 1).unwrap();
    assert_eq!(claims[0].payload, "faz o relatorio");
}
