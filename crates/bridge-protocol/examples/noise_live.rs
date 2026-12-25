//! Live Noise gateway proof: status/count metadata only, never values.
//! Usage: noise_live [read_method] [--chat] [--history-meta]
use bridge_core::Engine;
use bridge_protocol::noise::NoiseEngine;
use std::io::Write;
use std::time::Instant;

#[tokio::main]
async fn main() {
    bridge_core::install_tls_crypto_provider();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let read_method = args
        .iter()
        .find(|a| !a.starts_with("--"))
        .map(|s| s.as_str())
        .unwrap_or("sessions.list");
    let engine = NoiseEngine::new();
    match engine.client().live_probe(read_method).await {
        Ok(report) => {
            println!("session_status={:?}", report.auth.session_status);
            println!("auth_check_status={:?}", report.auth.auth_check_status);
            println!("hatch_token_status={:?}", report.auth.hatch_token_status);
            println!("wake_status={:?}", report.auth.wake_status);
            println!("vm_id_present={}", report.auth.vm_id_present);
            println!("websocket_upgrade={}", report.websocket_upgrade);
            println!("noise_handshake={}", report.noise_handshake);
            println!("read_method={:?}", report.read_method);
            println!("read_status={:?}", report.read_status);
        }
        Err(err) => {
            let report = engine.client().report().await;
            println!("session_status={:?}", report.auth.session_status);
            println!("auth_check_status={:?}", report.auth.auth_check_status);
            println!("hatch_token_status={:?}", report.auth.hatch_token_status);
            println!("wake_status={:?}", report.auth.wake_status);
            println!("websocket_upgrade={}", report.websocket_upgrade);
            println!("noise_handshake={}", report.noise_handshake);
            println!("error={err}");
            std::process::exit(1);
        }
    }
    if args.iter().any(|a| a == "--history-meta") {
        // Metadata only: counts/seq/role/status/text lengths, never text.
        match engine
            .raw("chat.history", serde_json::json!({"limit": 15}))
            .await
        {
            Ok(result) => {
                let events = result
                    .get("chat_events")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                println!("history_events={}", events.len());
                if let Some(first) = events.last() {
                    let mut keys: Vec<&str> = first
                        .as_object()
                        .map(|o| o.keys().map(|k| k.as_str()).collect())
                        .unwrap_or_default();
                    keys.sort_unstable();
                    println!("event_keys={}", keys.join(","));
                    let mut pkeys: Vec<&str> = first
                        .get("payload")
                        .and_then(|v| v.as_object())
                        .map(|o| o.keys().map(|k| k.as_str()).collect())
                        .unwrap_or_default();
                    pkeys.sort_unstable();
                    println!("payload_keys={}", pkeys.join(","));
                }
                for event in &events {
                    let payload = event.get("payload").cloned().unwrap_or_default();
                    let text_len = ["display_text", "text"]
                        .iter()
                        .filter_map(|k| {
                            event
                                .get(k)
                                .and_then(|v| v.as_str())
                                .or_else(|| payload.get(k).and_then(|v| v.as_str()))
                        })
                        .map(|t| t.chars().count())
                        .max()
                        .unwrap_or(0);
                    println!(
                        "event seq={} role={} event_name={} status={} text_chars={} reply_to={} reply_to_kind={} reply_to_len={}",
                        event.get("seq").map(|v| v.to_string()).unwrap_or_default(),
                        event.get("role").and_then(|v| v.as_str()).unwrap_or("-"),
                        event
                            .get("event_name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("-"),
                        payload
                            .get("status")
                            .and_then(|v| v.as_str())
                            .or_else(|| event.get("status").and_then(|v| v.as_str()))
                            .unwrap_or("-"),
                        text_len,
                        event.get("reply_to_message_id").is_some_and(|v| !v.is_null())
                            || payload
                                .get("reply_to_message_id")
                                .is_some_and(|v| !v.is_null()),
                        match event.get("reply_to_message_id") {
                            Some(serde_json::Value::String(_)) => "string",
                            Some(serde_json::Value::Null) => "null",
                            Some(_) => "other",
                            None => "absent",
                        },
                        event
                            .get("reply_to_message_id")
                            .and_then(|v| v.as_str())
                            .map(|t| t.chars().count())
                            .unwrap_or(0)
                    );
                }
            }
            Err(err) => {
                println!("history_error={err}");
                std::process::exit(1);
            }
        }
    }
    if args.iter().any(|a| a == "--chat") {
        let started = Instant::now();
        println!("chat_started=true");
        let _ = std::io::stdout().flush();
        match engine.send_text("Responda só: ok", None).await {
            Ok(text) => {
                println!("chat_elapsed_s={}", started.elapsed().as_secs());
                println!("chat_reply_present={}", !text.trim().is_empty());
                println!("chat_reply_chars={}", text.chars().count());
            }
            Err(err) => {
                println!("chat_elapsed_s={}", started.elapsed().as_secs());
                println!("chat_error={err}");
                std::process::exit(1);
            }
        }
    }
    engine.close().await;
}
