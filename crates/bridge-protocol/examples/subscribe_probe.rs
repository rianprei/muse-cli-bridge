//! Subscribe probe: does chat.subscribe push token/partial records during
//! a turn? Metadata only (times, keys, text lengths), never content.
use bridge_protocol::noise::NoiseEngine;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

fn text_lens(v: &Value, out: &mut Vec<String>, depth: usize) {
    if depth > 3 {
        return;
    }
    match v {
        Value::Object(map) => {
            for (k, val) in map {
                if let Some(t) = val.as_str() {
                    if k.contains("text") || k == "delta" || k == "content" {
                        out.push(format!("{k}_len={}", t.len()));
                    }
                } else {
                    text_lens(val, out, depth + 1);
                }
            }
        }
        Value::Array(items) => {
            for item in items.iter().take(3) {
                text_lens(item, out, depth + 1);
            }
        }
        _ => {}
    }
}

#[tokio::main]
async fn main() {
    bridge_core::install_tls_crypto_provider();
    let method = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "chat.subscribe".into());
    let home = std::env::var("HOME").unwrap();
    let persisted = std::fs::read_to_string(format!(
        "{home}/.config/muse-cli-bridge/brain-session-deskdive.json"
    ))
    .expect("persisted brain session");
    let parsed: Value = serde_json::from_str(&persisted).unwrap();
    let session_id = parsed["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();
    println!("session_id_present=true method={method}");
    let started = Instant::now();
    let stop = Arc::new(AtomicBool::new(false));
    let sub_engine = NoiseEngine::new();
    let sub_client = sub_engine.client();
    let stop2 = stop.clone();
    let body = json!({"session_id": session_id});
    let sub = tokio::spawn(async move {
        let result = sub_client
            .subscribe(
                &method,
                &body,
                move |record| {
                    let mut keys: Vec<&str> = record
                        .as_object()
                        .map(|o| o.keys().map(|k| k.as_str()).collect())
                        .unwrap_or_default();
                    keys.sort_unstable();
                    let mut lens = Vec::new();
                    text_lens(&record, &mut lens, 0);
                    let mut pkeys: Vec<&str> = record["payload"]
                        .as_object()
                        .map(|o| o.keys().map(|k| k.as_str()).collect())
                        .unwrap_or_default();
                    pkeys.sort_unstable();
                    println!(
                        "t={:.3}s seq={} event={} type={} payload_keys={} {}",
                        started.elapsed().as_secs_f64(),
                        record["seq"],
                        record["event"].as_str().unwrap_or("?"),
                        record["type"].as_str().unwrap_or("?"),
                        pkeys.join(","),
                        lens.join(" ")
                    );
                },
                &stop2,
            )
            .await;
        println!("subscribe ended: {result:?}");
    });
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let send_engine = NoiseEngine::new();
    let prompt = "[f3-subscribe-probe] Nao use ferramentas. Escreva um texto longo e continuo, sem listas, com pelo menos 500 palavras, descrevendo uma cidade costeira imaginaria ao amanhecer.";
    let send_body = json!({"session_id": session_id, "items": [{"type": "text", "text": prompt}]});
    match send_engine
        .client()
        .request_raw("chat.send", Some(&send_body), None)
        .await
    {
        Ok(raw) => println!(
            "t={:.3}s chat.send ack bytes={}",
            started.elapsed().as_secs_f64(),
            raw.len()
        ),
        Err(e) => println!("chat.send error: {e}"),
    }
    tokio::time::sleep(std::time::Duration::from_secs(14)).await;
    stop.store(true, Ordering::Relaxed);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), sub).await;
    println!("probe done t={:.3}s", started.elapsed().as_secs_f64());
}
