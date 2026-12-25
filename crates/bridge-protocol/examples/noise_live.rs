//! Live Noise gateway proof: status/count metadata only, never values.
//! Usage: noise_live [read_method] [--chat]
use bridge_core::Engine;
use bridge_protocol::noise::NoiseEngine;

#[tokio::main]
async fn main() {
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
    if args.iter().any(|a| a == "--chat") {
        match engine.send_text("Responda só: ok", None).await {
            Ok(text) => {
                println!("chat_reply_present={}", !text.trim().is_empty());
                println!("chat_reply_chars={}", text.chars().count());
            }
            Err(err) => {
                println!("chat_error={err}");
                std::process::exit(1);
            }
        }
    }
    engine.close().await;
}
