//! Best-of-N panel + judge and video-task webhooks.
//!
//! Panel shape inspired by kenxyzt/musemux (MIT): one prompt fanned out
//! to N candidates (1..=4), then a judge grades every answer (scores,
//! winner, reasoning, revision notes). Reimplemented in Rust; no code
//! copied. Multi-account fan-out is optional and OFF by default
//! (`MUSE_BRIDGE_PANEL_MULTI_ACCOUNT=1` plus accounts injected by the
//! binary crate via `ServerState::with_panel_accounts`); without it all
//! candidates run sequentially on the primary engine, each in its own
//! ephemeral session id.
//!
//! Task/webhook shape inspired by lynbyte/muse-gateway (MIT): a video
//! task is created with POST, polled with GET, and a terminal webhook
//! callback fires on completion/failure. Webhook URLs are validated
//! (http/https only, no embedded credentials, cloud-metadata hosts
//! refused), redirects are never followed, delivery is retried a
//! bounded number of times, and an optional HMAC-SHA256 signature
//! (`MUSE_BRIDGE_WEBHOOK_SECRET`) is sent as `x-bridge-signature`.
//! Neither the URL nor the secret is ever logged or echoed back.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const PANEL_MULTI_ACCOUNT_ENV: &str = "MUSE_BRIDGE_PANEL_MULTI_ACCOUNT";
pub const WEBHOOK_SECRET_ENV: &str = "MUSE_BRIDGE_WEBHOOK_SECRET";
pub const PANEL_MAX_N: usize = 4;
const PANEL_PROMPT_MAX_CHARS: usize = 32_000;
const WEBHOOK_URL_MAX_CHARS: usize = 2_048;
pub const WEBHOOK_MAX_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, Copy, Default)]
pub struct PanelConfig {
    /// Multi-account fan-out. Default `false`: candidates share the
    /// primary engine sequentially.
    pub multi_account: bool,
}

impl PanelConfig {
    pub fn from_env() -> Self {
        Self {
            multi_account: std::env::var(PANEL_MULTI_ACCOUNT_ENV)
                .map(|v| env_truthy(&v))
                .unwrap_or(false),
        }
    }
}

fn env_truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

#[derive(Debug, Clone)]
pub struct PanelRequest {
    pub messages: Vec<Value>,
    /// Plain-text rendering of the ask, for the judge prompt.
    pub prompt_text: String,
    pub model: Option<String>,
    pub n: usize,
    pub judge: bool,
    pub rubric: Option<String>,
    /// Requested account labels (multi-account mode only).
    pub accounts: Vec<String>,
}

fn message_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Parse `POST /v1/panel` body. Errors are fixed, secret-free strings
/// safe to return verbatim.
pub fn parse_panel_request(body: &Value) -> Result<PanelRequest, &'static str> {
    let n = match body.get("n") {
        None | Some(Value::Null) => 3,
        Some(Value::Number(num)) => {
            num.as_u64()
                .filter(|n| (1..=PANEL_MAX_N as u64).contains(n))
                .ok_or("n must be an integer between 1 and 4")? as usize
        }
        Some(_) => return Err("n must be an integer between 1 and 4"),
    };
    let judge = match body.get("judge") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err("judge must be a boolean"),
    };
    let model = match body.get("model") {
        None | Some(Value::Null) => None,
        Some(Value::String(model)) if !model.trim().is_empty() => {
            Some(model.trim().chars().take(200).collect())
        }
        Some(_) => return Err("model must be a non-empty string"),
    };
    let rubric = match body.get("rubric").or_else(|| body.get("judge_prompt")) {
        None | Some(Value::Null) => None,
        Some(Value::String(rubric)) if rubric.chars().count() <= 4_000 => {
            Some(rubric.trim().to_string()).filter(|r| !r.is_empty())
        }
        Some(_) => return Err("rubric must be a string of at most 4000 characters"),
    };
    let accounts = match body.get("accounts") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            if items.len() > PANEL_MAX_N {
                return Err("accounts must list at most 4 labels");
            }
            let mut labels = Vec::new();
            for item in items {
                let label = item
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.chars().count() <= 64)
                    .ok_or("accounts must be non-empty string labels")?;
                labels.push(label.to_string());
            }
            labels
        }
        Some(_) => return Err("accounts must be an array of string labels"),
    };

    let mut messages: Vec<Value> = Vec::new();
    if let Some(system) = body.get("system") {
        let system = system
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or("system must be a non-empty string")?;
        messages.push(json!({"role": "system", "content": system}));
    }
    let prompt_text = match (body.get("prompt"), body.get("messages")) {
        (Some(prompt), None) => {
            let prompt = prompt
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("prompt must be a non-empty string")?;
            if prompt.chars().count() > PANEL_PROMPT_MAX_CHARS {
                return Err("prompt is longer than 32000 characters");
            }
            messages.push(json!({"role": "user", "content": prompt}));
            prompt.to_string()
        }
        (None, Some(Value::Array(items))) if !items.is_empty() && items.len() <= 64 => {
            let mut rendered = Vec::new();
            for item in items {
                if !item.is_object() {
                    return Err("messages must be an array of message objects");
                }
                rendered.push(message_text(item));
                messages.push(item.clone());
            }
            let text = rendered.join("\n");
            if text.trim().is_empty() || text.chars().count() > PANEL_PROMPT_MAX_CHARS {
                return Err("messages must carry text of at most 32000 characters");
            }
            text
        }
        (Some(_), Some(_)) => return Err("send either prompt or messages, not both"),
        _ => return Err("prompt or messages is required"),
    };

    Ok(PanelRequest {
        messages,
        prompt_text,
        model,
        n,
        judge,
        rubric,
        accounts,
    })
}

/// Judge instruction: grade blind (candidates are numbered, account
/// labels are never shown), answer with one JSON object only.
pub fn judge_messages(
    prompt_text: &str,
    rubric: Option<&str>,
    candidates: &[(usize, &str)],
) -> Vec<Value> {
    let mut listing = String::new();
    for (index, text) in candidates {
        listing.push_str(&format!("\n--- Candidate {index} ---\n{text}\n"));
    }
    let rubric = rubric
        .unwrap_or("correctness, completeness, clarity and usefulness for the original request");
    let instruction = format!(
        "You are the judge of a best-of-N panel. Grade every candidate answer \
         to the request below on: {rubric}. Score each candidate from 0 to 10 \
         (decimals allowed), pick exactly one winner, and give short revision \
         notes for the winner.\n\nRequest:\n{prompt_text}\n{listing}\n\
         Reply with ONLY one JSON object, no markdown fences, in exactly this \
         shape: {{\"scores\": [{{\"index\": <candidate index>, \"score\": <0-10>}}], \
         \"winner_index\": <candidate index>, \"reasoning\": \"<why the winner wins>\", \
         \"revision_notes\": \"<how to improve the winner>\"}}"
    );
    vec![json!({"role": "user", "content": instruction})]
}

#[derive(Debug, Clone, PartialEq)]
pub struct JudgeVerdict {
    /// (candidate index, score 0..=10) for every graded candidate.
    pub scores: Vec<(usize, f64)>,
    pub winner_index: usize,
    pub reasoning: String,
    pub revision_notes: String,
    /// `judge` when parsed from the judge answer, `fallback` otherwise.
    pub source: &'static str,
}

/// Parse the judge answer tolerantly (first JSON object in the text).
/// Any failure falls back deterministically to the longest candidate,
/// so a panel never dies because the judge rambled.
pub fn parse_judge(text: &str, candidates: &[(usize, &str)]) -> JudgeVerdict {
    let fallback = |reason: &str| {
        let winner = candidates
            .iter()
            .max_by_key(|(_, text)| text.chars().count())
            .map(|(index, _)| *index)
            .unwrap_or(0);
        JudgeVerdict {
            scores: candidates.iter().map(|(index, _)| (*index, 0.0)).collect(),
            winner_index: winner,
            reasoning: reason.to_string(),
            revision_notes: String::new(),
            source: "fallback",
        }
    };
    let Some(start) = text.find('{') else {
        return fallback("judge returned no JSON verdict; longest candidate selected");
    };
    let Some(end) = text.rfind('}') else {
        return fallback("judge returned no JSON verdict; longest candidate selected");
    };
    let Ok(value) = serde_json::from_str::<Value>(&text[start..=end]) else {
        return fallback("judge verdict was not valid JSON; longest candidate selected");
    };
    let valid: Vec<usize> = candidates.iter().map(|(index, _)| *index).collect();
    let mut scores: Vec<(usize, f64)> = Vec::new();
    if let Some(items) = value.get("scores").and_then(Value::as_array) {
        for item in items {
            if let (Some(index), Some(score)) = (
                item.get("index").and_then(Value::as_u64),
                item.get("score").and_then(Value::as_f64),
            ) {
                let index = index as usize;
                if valid.contains(&index) && !scores.iter().any(|(i, _)| *i == index) {
                    scores.push((index, score.clamp(0.0, 10.0)));
                }
            }
        }
    }
    for index in &valid {
        if !scores.iter().any(|(i, _)| i == index) {
            scores.push((*index, 0.0));
        }
    }
    scores.sort_by_key(|(index, _)| *index);
    let winner = value
        .get("winner_index")
        .and_then(Value::as_u64)
        .map(|index| index as usize)
        .filter(|index| valid.contains(index))
        .unwrap_or_else(|| {
            scores
                .iter()
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(index, _)| *index)
                .unwrap_or(0)
        });
    let text_field = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .chars()
            .take(4_000)
            .collect::<String>()
    };
    JudgeVerdict {
        scores,
        winner_index: winner,
        reasoning: text_field("reasoning"),
        revision_notes: text_field("revision_notes"),
        source: "judge",
    }
}

// -- webhooks ---------------------------------------------------------------

/// Validate a caller-supplied webhook URL. Loopback/private targets are
/// allowed on purpose (local bots are the use case); embedded
/// credentials and cloud-metadata endpoints are not. The returned URL
/// is stored in memory only and never logged or echoed.
pub fn validate_webhook_url(raw: &str) -> Result<String, &'static str> {
    let raw = raw.trim();
    if raw.is_empty() || raw.chars().count() > WEBHOOK_URL_MAX_CHARS {
        return Err("webhook_url must be a string of at most 2048 characters");
    }
    let url = url::Url::parse(raw).map_err(|_| "webhook_url must be a valid http(s) URL")?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("webhook_url must use http or https");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("webhook_url must not embed credentials");
    }
    let host = url
        .host_str()
        .ok_or("webhook_url must include a host")?
        .to_ascii_lowercase();
    if host == "169.254.169.254"
        || host == "metadata.google.internal"
        || host == "metadata"
        || host == "fd00:ec2::254"
    {
        return Err("webhook_url host is not allowed");
    }
    Ok(url.to_string())
}

/// HMAC-SHA256 (RFC 2104) over the exact payload bytes, hex encoded.
/// Implemented on `sha2` so no extra crypto dependency is needed.
pub fn webhook_signature(secret: &str, payload: &[u8]) -> String {
    let mut key = secret.as_bytes().to_vec();
    if key.len() > 64 {
        key = Sha256::digest(&key).to_vec();
    }
    key.resize(64, 0);
    let inner_pad: Vec<u8> = key.iter().map(|b| b ^ 0x36).collect();
    let outer_pad: Vec<u8> = key.iter().map(|b| b ^ 0x5c).collect();
    let mut inner = Sha256::new();
    inner.update(&inner_pad);
    inner.update(payload);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(&outer_pad);
    outer.update(inner_hash);
    outer
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn install_tls_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls_rustcrypto::provider().install_default();
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebhookOutcome {
    pub delivered: bool,
    pub attempts: u32,
    pub last_status: Option<u16>,
}

/// POST the payload to the webhook, retrying transport errors and
/// 5xx/429 a bounded number of times. Redirects are never followed
/// (a 3xx is a failure, so a webhook cannot bounce the bridge at a
/// metadata endpoint). Success is any 2xx.
pub async fn deliver_webhook(
    url: &str,
    payload: &Value,
    secret: Option<&str>,
    event: &str,
) -> WebhookOutcome {
    install_tls_crypto_provider();
    let body = payload.to_string();
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10))
        .build()
    {
        Ok(client) => client,
        Err(_) => {
            return WebhookOutcome {
                delivered: false,
                attempts: 0,
                last_status: None,
            }
        }
    };
    let mut outcome = WebhookOutcome {
        delivered: false,
        attempts: 0,
        last_status: None,
    };
    for attempt in 1..=WEBHOOK_MAX_ATTEMPTS {
        outcome.attempts = attempt;
        let mut request = client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("x-bridge-event", event)
            .body(body.clone());
        if let Some(secret) = secret.filter(|s| !s.is_empty()) {
            request = request.header(
                "x-bridge-signature",
                format!("sha256={}", webhook_signature(secret, body.as_bytes())),
            );
        }
        match request.send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                outcome.last_status = Some(status);
                if (200..300).contains(&status) {
                    outcome.delivered = true;
                    return outcome;
                }
                if status != 429 && status < 500 {
                    return outcome;
                }
            }
            Err(_) => outcome.last_status = None,
        }
        if attempt < WEBHOOK_MAX_ATTEMPTS {
            tokio::time::sleep(std::time::Duration::from_millis(250 * u64::from(attempt))).await;
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_request_defaults_and_bounds() {
        let req = parse_panel_request(&json!({"prompt": "hi"})).unwrap();
        assert_eq!(req.n, 3);
        assert!(req.judge);
        assert!(req.accounts.is_empty());
        assert!(parse_panel_request(&json!({"prompt": "hi", "n": 0})).is_err());
        assert!(parse_panel_request(&json!({"prompt": "hi", "n": 5})).is_err());
        assert!(parse_panel_request(&json!({"prompt": "hi", "messages": []})).is_err());
        assert!(parse_panel_request(&json!({})).is_err());
        let req = parse_panel_request(&json!({
            "messages": [{"role": "user", "content": "q"}],
            "n": 2,
            "judge": false,
            "accounts": ["a", "b"],
        }))
        .unwrap();
        assert_eq!(req.prompt_text, "q");
        assert_eq!(req.accounts, vec!["a", "b"]);
    }

    #[test]
    fn judge_parse_clamps_and_falls_back() {
        let candidates = vec![(0, "short"), (1, "a much longer answer")];
        let verdict = parse_judge(
            "noise {\"scores\":[{\"index\":0,\"score\":42},{\"index\":9,\"score\":1}],\
             \"winner_index\":9,\"reasoning\":\"r\",\"revision_notes\":\"n\"} tail",
            &candidates,
        );
        assert_eq!(verdict.source, "judge");
        assert_eq!(verdict.scores, vec![(0, 10.0), (1, 0.0)]);
        // Invalid winner falls back to the highest score.
        assert_eq!(verdict.winner_index, 0);
        let verdict = parse_judge("no json here", &candidates);
        assert_eq!(verdict.source, "fallback");
        assert_eq!(verdict.winner_index, 1);
    }

    #[test]
    fn webhook_url_validation() {
        assert!(validate_webhook_url("http://127.0.0.1:9999/hook").is_ok());
        assert!(validate_webhook_url("https://example.test/hook?x=1").is_ok());
        assert!(validate_webhook_url("ftp://example.test/hook").is_err());
        assert!(validate_webhook_url("https://user:pass@example.test/hook").is_err());
        assert!(validate_webhook_url("http://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_webhook_url("not a url").is_err());
    }

    #[test]
    fn hmac_sha256_known_vector() {
        // RFC 4231 test case 2.
        assert_eq!(
            webhook_signature("Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }
}
