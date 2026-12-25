//! Capability routing decision + `routes.yaml` policy.
//!
//! The decision half of `src/muse_cli_bridge/router.py` (streaming/fallback
//! execution belongs to bridge-protocol's `Router`, which consumes
//! [`RouteDecision::ranked`]). Decision order:
//!
//! 1. explicit `req.engine` (`--engine` / MCP `engine` argument),
//! 2. media capability intent (image / video / multi_account) -> CDP,
//! 3. personal-agent intent (goal / idea / feed / minha sessão /
//!    what did I ask muse) -> Noise,
//! 4. code default -> first engine with the `code` capability.
//!
//! A YAML policy at `~/.config/muse-cli-bridge/routes.yaml` may reorder the
//! rules and/or the engine preference list, but it can never override an
//! explicit engine selection. Policy parsing is best-effort: a missing or
//! malformed file silently falls back to the built-in order, and no file
//! content is ever logged.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::Value;

use crate::config::routes_policy_path;
use crate::errors::BridgeError;
use crate::models::{ChatRequest, EngineKind};

pub const DEFAULT_RULES: [&str; 4] = ["explicit", "capability", "personal", "code"];

const MEDIA_TOKENS: &[(&str, &[&str])] = &[
    (
        "image",
        &[
            "image",
            "imagem",
            "foto",
            "photo",
            "picture",
            "gerar imagem",
        ],
    ),
    ("video", &["video", "clip", "gerar video"]),
    (
        "multi_account",
        &[
            "multi account",
            "multi-account",
            "multiaccount",
            "multiple accounts",
            "varias contas",
        ],
    ),
];

const PERSONAL_TOKENS: &[&str] = &[
    "goal",
    "idea",
    "feed",
    "minha sessao",
    "minhas sessoes",
    "what did i ask muse",
];

const PERSONAL_CAPS: &[&str] = &["goals", "ideas", "feed", "sessions"];

/// Fold accents and case so Portuguese and English intents match tokens
/// (Python `_normalize`: NFKD + ascii-ignore + lower + whitespace squeeze).
/// Covers the Latin-1 / Latin Extended-A letters Portuguese text uses;
/// anything else non-ASCII is dropped, like the Python ascii encode.
pub fn normalize(text: &str) -> String {
    let mut folded = String::with_capacity(text.len());
    for ch in text.chars() {
        match fold_char(ch) {
            Some(base) => folded.push(base),
            None if ch.is_ascii() => folded.push(ch),
            None => {}
        }
    }
    folded
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn fold_char(ch: char) -> Option<char> {
    Some(match ch {
        'à'..='å' | 'À'..='Å' | 'ā' | 'Ā' | 'ă' | 'Ă' | 'ą' | 'Ą' => 'a',
        'ç' | 'Ç' | 'ć' | 'Ć' | 'ĉ' | 'Ĉ' | 'ċ' | 'Ċ' | 'č' | 'Č' => 'c',
        'ď' | 'Ď' | 'đ' | 'Đ' => 'd',
        'è'..='ë' | 'È'..='Ë' | 'ē' | 'Ē' | 'ĕ' | 'Ĕ' | 'ė' | 'Ė' | 'ę' | 'Ę' | 'ě' | 'Ě' => {
            'e'
        }
        'ĝ' | 'Ĝ' | 'ğ' | 'Ğ' | 'ġ' | 'Ġ' | 'ģ' | 'Ģ' => 'g',
        'ĥ' | 'Ĥ' | 'ħ' | 'Ħ' => 'h',
        'ì'..='ï' | 'Ì'..='Ï' | 'ĩ' | 'Ĩ' | 'ī' | 'Ī' | 'ĭ' | 'Ĭ' | 'į' | 'Į' | 'ı' => {
            'i'
        }
        'ĵ' | 'Ĵ' => 'j',
        'ķ' | 'Ķ' => 'k',
        'ĺ' | 'Ĺ' | 'ļ' | 'Ļ' | 'ľ' | 'Ľ' | 'ŀ' | 'Ŀ' | 'ł' | 'Ł' => 'l',
        'ñ' | 'Ñ' | 'ń' | 'Ń' | 'ņ' | 'Ņ' | 'ň' | 'Ň' => 'n',
        'ò'..='ö' | 'Ò'..='Ö' | 'ø' | 'Ø' | 'ō' | 'Ō' | 'ŏ' | 'Ŏ' | 'ő' | 'Ő' => 'o',
        'ŕ' | 'Ŕ' | 'ŗ' | 'Ŗ' | 'ř' | 'Ř' => 'r',
        'ś' | 'Ś' | 'ŝ' | 'Ŝ' | 'ş' | 'Ş' | 'š' | 'Š' => 's',
        'ţ' | 'Ţ' | 'ť' | 'Ť' | 'ŧ' | 'Ŧ' => 't',
        'ù'..='ü'
        | 'Ù'..='Ü'
        | 'ũ'
        | 'Ũ'
        | 'ū'
        | 'Ū'
        | 'ŭ'
        | 'Ŭ'
        | 'ů'
        | 'Ů'
        | 'ű'
        | 'Ű'
        | 'ų'
        | 'Ų' => 'u',
        'ý' | 'Ý' | 'ÿ' | 'ŷ' | 'Ŷ' => 'y',
        'ź' | 'Ź' | 'ż' | 'Ż' | 'ž' | 'Ž' => 'z',
        _ => return None,
    })
}

/// Flatten message text parts into one normalized string.
pub fn request_text(req: &ChatRequest) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for message in &req.messages {
        let Some(content) = message.get("content") else {
            continue;
        };
        match content {
            Value::String(text) => parts.push(text),
            Value::Array(items) => {
                for part in items {
                    match part {
                        Value::String(text) => parts.push(text),
                        Value::Object(map) => {
                            if let Some(text) = map.get("text").and_then(|t| t.as_str()) {
                                parts.push(text);
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    normalize(&parts.join(" "))
}

pub fn media_capability(text: &str) -> Option<&'static str> {
    MEDIA_TOKENS
        .iter()
        .find(|(_, tokens)| tokens.iter().any(|token| text.contains(token)))
        .map(|(capability, _)| *capability)
}

pub fn has_personal_intent(text: &str) -> bool {
    PERSONAL_TOKENS.iter().any(|token| text.contains(token))
}

/// Validated subset of routes.yaml that the router actually consumes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutePolicy {
    pub rules: Vec<String>,
    pub engines: Vec<String>,
}

impl Default for RoutePolicy {
    fn default() -> Self {
        RoutePolicy {
            rules: DEFAULT_RULES.iter().map(|s| s.to_string()).collect(),
            engines: Vec::new(),
        }
    }
}

/// Accept a YAML list or a comma-separated string of plain names.
fn names(value: Option<&serde_yaml::Value>) -> Vec<String> {
    match value {
        Some(serde_yaml::Value::String(text)) => text
            .split(',')
            .map(|part| part.trim().to_string())
            .filter(|part| !part.is_empty())
            .collect(),
        Some(serde_yaml::Value::Sequence(items)) => items
            .iter()
            .filter_map(|item| item.as_str())
            .map(|item| item.trim().to_string())
            .filter(|item| !item.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

/// Read routes.yaml if present; ignore anything we cannot safely use.
pub fn load_policy(path: Option<&Path>, engine_names: &[&str]) -> RoutePolicy {
    let target = match path {
        Some(path) => path.to_path_buf(),
        None => routes_policy_path(),
    };
    let Ok(raw) = std::fs::read_to_string(&target) else {
        return RoutePolicy::default();
    };
    let Ok(data) = serde_yaml::from_str::<serde_yaml::Value>(&raw) else {
        return RoutePolicy::default();
    };
    let Some(map) = data.as_mapping() else {
        return RoutePolicy::default();
    };
    let get = |key: &str| map.get(serde_yaml::Value::String(key.to_string()));
    let mut raw_rules = names(get("rules"));
    let raw_order = names(get("order"));
    let mut raw_engines = names(get("engines"));
    if raw_engines.is_empty() {
        raw_engines = names(get("preference"));
    }
    // `order` is the documented key; accept rule names or engine names in it.
    if !raw_order.is_empty()
        && raw_order
            .iter()
            .all(|n| DEFAULT_RULES.contains(&n.as_str()))
    {
        if raw_rules.is_empty() {
            raw_rules = raw_order;
        }
    } else if !raw_order.is_empty() && raw_engines.is_empty() {
        raw_engines = raw_order;
    }

    // Explicit is always evaluated first: a policy can never override --engine.
    let mut rules: Vec<String> = vec!["explicit".to_string()];
    for name in &raw_rules {
        if DEFAULT_RULES.contains(&name.as_str()) && name != "explicit" && !rules.contains(name) {
            rules.push(name.clone());
        }
    }
    for name in DEFAULT_RULES {
        if !rules.iter().any(|r| r == name) {
            rules.push(name.to_string());
        }
    }
    let mut engines: Vec<String> = Vec::new();
    for name in raw_engines {
        if engine_names.contains(&name.as_str()) && !engines.contains(&name) {
            engines.push(name);
        }
    }
    RoutePolicy { rules, engines }
}

/// One routable engine: a name plus its advertised capabilities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineDescriptor {
    pub name: String,
    pub capabilities: BTreeSet<String>,
}

impl EngineDescriptor {
    pub fn new(
        name: impl Into<String>,
        capabilities: impl IntoIterator<Item = &'static str>,
    ) -> Self {
        EngineDescriptor {
            name: name.into(),
            capabilities: capabilities.into_iter().map(|c| c.to_string()).collect(),
        }
    }

    pub fn from_kind(kind: EngineKind) -> Self {
        EngineDescriptor {
            name: kind.as_str().to_string(),
            capabilities: kind
                .capabilities()
                .into_iter()
                .map(|c| c.to_string())
                .collect(),
        }
    }

    /// The three real engines in router construction order (noise first),
    /// so `route --explain` needs no engine process or credential.
    pub fn canonical() -> Vec<EngineDescriptor> {
        EngineKind::ROUTER_ORDER
            .iter()
            .map(|kind| EngineDescriptor::from_kind(*kind))
            .collect()
    }
}

/// One ranked candidate: engine name, the rule that ranked it, and whether
/// it is a fixed explicit selection (the only single-element chain).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankedEngine {
    pub name: String,
    pub rule: String,
    pub fixed: bool,
}

/// The routing decision surface over a fixed engine set + policy.
#[derive(Debug, Clone)]
pub struct RouteDecision {
    engines: Vec<EngineDescriptor>,
    policy: RoutePolicy,
}

impl RouteDecision {
    pub fn new(engines: Vec<EngineDescriptor>, policy_path: Option<&Path>) -> Self {
        let names: Vec<&str> = engines.iter().map(|e| e.name.as_str()).collect();
        let policy = load_policy(policy_path, &names);
        RouteDecision { engines, policy }
    }

    pub fn with_policy(engines: Vec<EngineDescriptor>, policy: RoutePolicy) -> Self {
        RouteDecision { engines, policy }
    }

    /// Canonical engines + the operator's routes.yaml (CLI `route`).
    pub fn canonical() -> Self {
        RouteDecision::new(EngineDescriptor::canonical(), None)
    }

    pub fn policy(&self) -> &RoutePolicy {
        &self.policy
    }

    fn ordered(&self) -> Vec<&EngineDescriptor> {
        let preference: Vec<&str> = if self.policy.engines.is_empty() {
            self.engines.iter().map(|e| e.name.as_str()).collect()
        } else {
            self.policy.engines.iter().map(|n| n.as_str()).collect()
        };
        let mut ordered: Vec<&EngineDescriptor> = preference
            .iter()
            .filter_map(|name| self.engines.iter().find(|e| &e.name == name))
            .collect();
        for engine in &self.engines {
            if !preference.contains(&engine.name.as_str()) {
                ordered.push(engine);
            }
        }
        ordered
    }

    fn with_fallback(
        matches: Vec<&EngineDescriptor>,
        ordered: &[&EngineDescriptor],
        rule: &str,
    ) -> Vec<RankedEngine> {
        let mut selected: Vec<&EngineDescriptor> = matches;
        for engine in ordered {
            if !selected.iter().any(|e| e.name == engine.name) {
                selected.push(engine);
            }
        }
        selected
            .into_iter()
            .map(|engine| RankedEngine {
                name: engine.name.clone(),
                rule: rule.to_string(),
                fixed: false,
            })
            .collect()
    }

    /// Candidates, primary first; the tail is the fallback chain.
    pub fn ranked(&self, req: &ChatRequest) -> Result<Vec<RankedEngine>, BridgeError> {
        if self.engines.is_empty() {
            return Ok(Vec::new());
        }
        let ordered = self.ordered();
        let text = request_text(req);
        for rule in &self.policy.rules {
            match rule.as_str() {
                "explicit" => {
                    let Some(requested) = req.engine.as_deref() else {
                        continue;
                    };
                    let Some(engine) = self.engines.iter().find(|e| e.name == requested) else {
                        return Err(BridgeError::missing_auth(
                            "requested engine is not configured",
                        )
                        .with_status(503));
                    };
                    return Ok(vec![RankedEngine {
                        name: engine.name.clone(),
                        rule: "explicit-engine".to_string(),
                        fixed: true,
                    }]);
                }
                "capability" => {
                    let Some(capability) = media_capability(&text) else {
                        continue;
                    };
                    let matches: Vec<_> = ordered
                        .iter()
                        .copied()
                        .filter(|e| e.capabilities.contains(capability))
                        .collect();
                    if !matches.is_empty() {
                        return Ok(Self::with_fallback(
                            matches,
                            &ordered,
                            &format!("capability-{capability}"),
                        ));
                    }
                }
                "personal" => {
                    if !has_personal_intent(&text) {
                        continue;
                    }
                    let matches: Vec<_> = ordered
                        .iter()
                        .copied()
                        .filter(|e| {
                            PERSONAL_CAPS
                                .iter()
                                .any(|cap| e.capabilities.contains(*cap))
                        })
                        .collect();
                    if !matches.is_empty() {
                        return Ok(Self::with_fallback(
                            matches,
                            &ordered,
                            "intent-personal-agent",
                        ));
                    }
                }
                "code" => {
                    let mut matches: Vec<_> = ordered
                        .iter()
                        .copied()
                        .filter(|e| e.capabilities.contains("code"))
                        .collect();
                    if matches.is_empty() {
                        matches = ordered.clone();
                    }
                    if !matches.is_empty() {
                        return Ok(Self::with_fallback(matches, &ordered, "default-code"));
                    }
                }
                _ => {}
            }
        }
        Ok(Self::with_fallback(
            ordered.clone(),
            &ordered,
            "default-code",
        ))
    }

    /// The primary engine name and the human-readable rule that picked it.
    pub fn choose(&self, req: &ChatRequest) -> Result<(String, String), BridgeError> {
        if self.engines.is_empty() {
            return Err(BridgeError::new("no engines configured").with_status(502));
        }
        let first = self
            .ranked(req)?
            .into_iter()
            .next()
            .expect("ranked non-empty");
        Ok((first.name, first.rule))
    }

    /// `"<engine>: <rule>"` for `route --explain`.
    pub fn explain(&self, req: &ChatRequest) -> Result<String, BridgeError> {
        let (engine, rule) = self.choose(req)?;
        Ok(format!("{engine}: {rule}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_support::temp_dir;
    use serde_json::json;

    fn decision() -> RouteDecision {
        RouteDecision::with_policy(EngineDescriptor::canonical(), RoutePolicy::default())
    }

    fn req(prompt: &str) -> ChatRequest {
        ChatRequest::user_prompt(prompt)
    }

    #[test]
    fn canonical_decision_cases() {
        // Port of test_router.py CASES.
        let router = decision();
        let mut code = req("refactor this function");
        code.tools = Some(vec![json!({"type": "function"})]);
        assert_eq!(router.choose(&code).unwrap().0, "noise");
        assert_eq!(
            router.choose(&req("quais minhas goals?")).unwrap().0,
            "noise"
        );
        assert_eq!(
            router.choose(&req("gera uma imagem de um gato")).unwrap().0,
            "cdp"
        );
        let mut explicit = req("oi");
        explicit.engine = Some("noise".into());
        assert_eq!(router.choose(&explicit).unwrap().0, "noise");
    }

    #[test]
    fn explain_reports_engine_and_rule() {
        assert_eq!(
            decision().explain(&req("refactor this function")).unwrap(),
            "noise: default-code"
        );
        assert_eq!(
            decision().explain(&req("minha sessão de ontem")).unwrap(),
            "noise: intent-personal-agent"
        );
        assert_eq!(
            decision().explain(&req("gera um video")).unwrap(),
            "cdp: capability-video"
        );
    }

    #[test]
    fn explicit_engine_is_fixed_and_unknown_is_503() {
        let mut explicit = req("oi");
        explicit.engine = Some("official".into());
        let ranked = decision().ranked(&explicit).unwrap();
        assert_eq!(ranked.len(), 1);
        assert!(ranked[0].fixed);
        assert_eq!(ranked[0].rule, "explicit-engine");

        let mut unknown = req("oi");
        unknown.engine = Some("nope".into());
        let err = decision().choose(&unknown).unwrap_err();
        assert_eq!(err.status_code(), 503);
    }

    #[test]
    fn no_engines_is_502() {
        let router = RouteDecision::with_policy(vec![], RoutePolicy::default());
        assert_eq!(router.choose(&req("oi")).unwrap_err().status_code(), 502);
    }

    #[test]
    fn yaml_rules_reorder_but_never_override_explicit() {
        // Port of test_yaml_rules_override_default_order_but_not_explicit_engine.
        let dir = temp_dir("routes");
        let policy = dir.join("routes.yaml");
        std::fs::write(&policy, "rules:\n  - personal\n  - code\n  - capability\n").unwrap();
        let router = RouteDecision::new(EngineDescriptor::canonical(), Some(&policy));
        // Media prompt also carries personal intent via "goal"; personal now
        // runs before capability, so noise wins over cdp.
        let media = req("gera uma imagem da minha goal");
        assert_eq!(router.choose(&media).unwrap().0, "noise");
        let mut explicit = req("gera uma imagem");
        explicit.engine = Some("noise".into());
        assert_eq!(router.choose(&explicit).unwrap().0, "noise");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn yaml_engine_preference_controls_order() {
        let dir = temp_dir("routes-pref");
        let policy = dir.join("routes.yaml");
        std::fs::write(&policy, "engines: [official, noise, cdp]\n").unwrap();
        let router = RouteDecision::new(EngineDescriptor::canonical(), Some(&policy));
        assert_eq!(
            router.explain(&req("refactor this function")).unwrap(),
            "official: default-code"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn broken_policy_file_is_ignored() {
        let dir = temp_dir("routes-broken");
        let policy = dir.join("routes.yaml");
        std::fs::write(&policy, "rules: [not-a-rule\n").unwrap();
        let router = RouteDecision::new(EngineDescriptor::canonical(), Some(&policy));
        assert_eq!(
            router.explain(&req("refactor this function")).unwrap(),
            "noise: default-code"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_folds_accents() {
        assert_eq!(normalize("Minha Sessão  AÇÃO"), "minha sessao acao");
    }
}
