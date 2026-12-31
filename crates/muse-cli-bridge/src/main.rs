//! Command-line entry point for muse-cli-bridge (Rust rewrite).
//!
//! Full CLI surface parity with `src/muse_cli_bridge/cli.py`: exec, doctor,
//! route, serve (HTTP / MCP stdio / ACP pass-through), chat, tui, trace,
//! tool list/call, hook list, automation list/add/run, device
//! status/refresh/mode/enroll/approvals/approve/daemon/autostart/register.
//!
//! Doctor, route, trace and the full device surface (daemon link,
//! refresh, enroll, approvals, autostart, register) run for real.
//! Serve/tool/hook/automation wire to bridge-server. Commands whose
//! sibling crate has not landed yet return an explicit TODO
//! error from `wiring::todo_error` — never a false success. No path prints
//! an upstream exception string: errors become fixed messages keyed by
//! status code or validated fixed codes.

mod wiring;

use std::io::{BufRead, Write};
use std::net::ToSocketAddrs;
use std::path::PathBuf;

use bridge_core::models::{ChatRequest, EngineKind};
use bridge_core::{doctor_report_with, Health, RouteDecision};
use clap::{Args, Parser, Subcommand};
use serde_json::{json, Map, Value};

pub const DEFAULT_BIND: &str = "127.0.0.1:8765";

#[derive(Parser)]
#[command(
    name = "muse-cli-bridge",
    about = "CLI-first bridge to muse.ai with pluggable engines"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run one prompt and print its answer
    Exec(ExecArgs),
    /// Report engine and credential status
    Doctor,
    /// Explain the engine a prompt would choose
    Route(RouteArgs),
    /// Run an HTTP, MCP stdio or ACP server
    Serve(ServeArgs),
    /// Interactive muse.ai TUI (Rust)
    Chat(ChatArgs),
    /// Interactive muse.ai TUI (Rust)
    Tui(ChatArgs),
    /// Show or set live model-activity tracing (on|off|status)
    Trace(TraceArgs),
    /// Inspect and call bridge tools
    Tool {
        #[command(subcommand)]
        command: ToolCommand,
    },
    /// Inspect configured hooks
    Hook {
        #[command(subcommand)]
        command: HookCommand,
    },
    /// Manage local automations
    Automation {
        #[command(subcommand)]
        command: AutomationCommand,
    },
    /// JSON-lines bridge for the Rust TUI (53 methods, stdio)
    #[command(hide = true)]
    Bridge,
    /// Per-client API keys for the loopback HTTP surface
    Keys {
        #[command(subcommand)]
        command: KeysCommand,
    },
    /// ACP agent server over stdio (Zed / JetBrains), real Muse backend
    Acp(AcpArgs),
    /// Async agent delegation inbox (lease + idempotency)
    Inbox {
        /// Inbox database path (default ~/.config/muse-cli-bridge/inbox.json)
        #[arg(long)]
        db: Option<PathBuf>,
        /// Append-only audit file (ids/kinds only, never payloads)
        #[arg(long)]
        audit: Option<PathBuf>,
        #[command(subcommand)]
        command: InboxCommand,
    },
    /// Muse device enrolment, daemon and legacy local state
    Device {
        #[command(subcommand)]
        command: DeviceCommand,
    },
}

#[derive(Args)]
struct ExecArgs {
    prompt: String,
    #[arg(long, default_value = "noise")]
    engine: String,
    #[arg(long)]
    model: Option<String>,
    /// Print one JSON line per chunk
    #[arg(long, conflicts_with = "text")]
    json: bool,
    /// Print only final text (default)
    #[arg(long)]
    text: bool,
}

#[derive(Args)]
struct RouteArgs {
    prompt: Option<String>,
    #[arg(long)]
    explain: bool,
}

#[derive(Args)]
struct ServeArgs {
    /// Serve OpenAI + Anthropic HTTP (default 127.0.0.1:8765)
    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = DEFAULT_BIND,
        value_name = "HOST:PORT",
        conflicts_with_all = ["mcp", "acp"]
    )]
    http: Option<String>,
    /// Serve MCP over stdin/stdout
    #[arg(long, conflicts_with = "acp")]
    mcp: bool,
    /// Pass stdio through to `muse acp`
    #[arg(long)]
    acp: bool,
    /// Extra arguments for `muse acp` (after `--`)
    #[arg(last = true)]
    passthrough: Vec<String>,
}

#[derive(Args)]
struct AcpArgs {
    /// Permission mode for cwd-confined tools: read-only|ask|auto
    #[arg(long, default_value = "ask", value_parser = ["read-only", "ask", "auto"])]
    mode: String,
    /// Enable `delegate <agent> <key>: <payload>` prompts via this inbox db
    #[arg(long)]
    inbox: Option<PathBuf>,
    /// Agent name used as delegation sender
    #[arg(long, default_value = "bridge")]
    agent: String,
    /// Append-only audit file (ids/kinds only, never prompts/payloads)
    #[arg(long)]
    audit: Option<PathBuf>,
}

#[derive(Subcommand)]
enum InboxCommand {
    /// Enqueue a delegation (idempotent by --key)
    Enqueue {
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
        #[arg(long)]
        key: String,
        #[arg(long)]
        payload: String,
    },
    /// Claim pending messages for an agent under a lease
    Claim {
        #[arg(long)]
        agent: String,
        #[arg(long, default_value_t = 120)]
        ttl: u64,
        #[arg(long, default_value_t = 1)]
        max: usize,
    },
    /// Acknowledge a claimed message (lease token required)
    Ack {
        #[arg(long)]
        id: String,
        #[arg(long)]
        token: String,
    },
    /// Negatively acknowledge: requeue with backoff / dead-letter
    Nack {
        #[arg(long)]
        id: String,
        #[arg(long)]
        token: String,
        #[arg(long, default_value_t = 0)]
        delay: u64,
        #[arg(long)]
        error: Option<String>,
    },
    /// List messages (never returns lease tokens)
    List {
        #[arg(long)]
        agent: Option<String>,
    },
    /// Queue depth counters
    Stats,
}

#[derive(Args)]
struct ChatArgs {
    #[arg(long)]
    engine: Option<String>,
    /// Launch the vendored TUI
    #[arg(long)]
    pro: bool,
    /// Extra TUI arguments (after `--`)
    #[arg(last = true)]
    passthrough: Vec<String>,
}

#[derive(Args)]
struct TraceArgs {
    #[arg(value_parser = ["on", "off", "status", "true", "false", "1", "0", "yes", "no"])]
    value: Option<String>,
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
enum ToolCommand {
    /// List the canonical 16-tool registry
    List {
        #[arg(long)]
        json: bool,
    },
    /// Call one tool with key=value arguments
    Call {
        name: String,
        /// key=value (JSON literals keep their type)
        arg: Vec<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum HookCommand {
    /// List configured names per phase
    List {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum KeysCommand {
    /// Create a client key (plaintext shown exactly once)
    Create {
        /// Client name, e.g. opencode
        name: String,
        /// Max requests per UTC day (omit = unlimited)
        #[arg(long)]
        daily_limit: Option<u64>,
        /// Comma-separated scopes: models,chat,health
        #[arg(long)]
        scopes: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List client keys (prefix + usage, never key material)
    List {
        #[arg(long)]
        json: bool,
    },
    /// Per-key usage counters
    Usage {
        #[arg(long)]
        json: bool,
    },
    /// Revoke a key by id (keeps usage history)
    Revoke { id: String },
    /// Delete a key by id
    Delete { id: String },
}

#[derive(Subcommand)]
enum AutomationCommand {
    /// List stored automations
    List {
        #[arg(long)]
        json: bool,
    },
    /// Store a private automation command
    Add {
        name: String,
        command: String,
        #[arg(long)]
        due_at: Option<f64>,
        #[arg(long)]
        interval: Option<f64>,
        #[arg(long)]
        json: bool,
    },
    /// Run due automations and reschedule them
    Run {
        #[arg(long)]
        now: Option<f64>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum DeviceCommand {
    /// Report device state (read-only)
    Status {
        #[arg(long)]
        json: bool,
        /// Isolated config dir (state/lock/dedupe/approvals) for tests
        #[arg(long = "config-dir")]
        config_dir: Option<String>,
        /// Isolated device.json state file
        #[arg(long)]
        state: Option<String>,
    },
    /// Renew an expired device token (fixed, secret-free output)
    Refresh {
        #[arg(long)]
        json: bool,
        /// Isolated config dir (state/lock/dedupe/approvals) for tests
        #[arg(long = "config-dir")]
        config_dir: Option<String>,
        /// Isolated device.json state file
        #[arg(long)]
        state: Option<String>,
    },
    /// Read or set approval posture: on-request | trusted | auto
    ///
    /// on-request  default and fail-closed: every mutating action asks.
    /// trusted     auto-approves in-workspace FILE edits only; shell asks.
    /// auto        executes every device command with no approval ask.
    /// Omit MODE to read the current value. Invalid modes are rejected,
    /// never defaulted to a permissive value.
    Mode {
        mode: Option<String>,
        #[arg(long)]
        json: bool,
        /// Isolated config dir (state/lock/dedupe/approvals) for tests
        #[arg(long = "config-dir")]
        config_dir: Option<String>,
        /// Isolated device.json state file
        #[arg(long)]
        state: Option<String>,
    },
    /// Enrol with Muse: --contact sends a code; bare reads it without echo
    Enroll {
        /// Email or phone used on muse.ai
        #[arg(long)]
        contact: Option<String>,
        #[arg(long)]
        json: bool,
        /// Isolated config dir (state/lock/dedupe/approvals) for tests
        #[arg(long = "config-dir")]
        config_dir: Option<String>,
        /// Isolated device.json state file
        #[arg(long)]
        state: Option<String>,
    },
    /// List pending device approvals with full details
    Approvals {
        #[arg(long)]
        json: bool,
        /// Isolated config dir (state/lock/dedupe/approvals) for tests
        #[arg(long = "config-dir")]
        config_dir: Option<String>,
        /// Isolated device.json state file
        #[arg(long)]
        state: Option<String>,
    },
    /// Grant or deny a pending device approval
    Approve {
        approval_id: String,
        /// Grant without a prompt
        #[arg(long, conflicts_with = "no")]
        yes: bool,
        /// Deny without a prompt
        #[arg(long)]
        no: bool,
        #[arg(long)]
        json: bool,
        /// Isolated config dir (state/lock/dedupe/approvals) for tests
        #[arg(long = "config-dir")]
        config_dir: Option<String>,
        /// Isolated device.json state file
        #[arg(long)]
        state: Option<String>,
    },
    /// Serve Muse link.invoke calls on this PC
    Daemon {
        /// Allowlisted root, repeatable (default: workspaces.json or cwd)
        #[arg(long = "workspace")]
        workspaces: Vec<String>,
        /// Exit after the link drops
        #[arg(long)]
        once: bool,
        /// Isolated config dir (state/lock/dedupe/approvals) for tests
        #[arg(long = "config-dir")]
        config_dir: Option<String>,
        /// Isolated device.json state file
        #[arg(long)]
        state: Option<String>,
        /// Register this node id instead of the enrolled one (separate
        /// live-test node; must be homelink-*)
        #[arg(long = "node-id")]
        node_id: Option<String>,
        /// Display name advertised in link.register
        #[arg(long = "display-name")]
        display_name: Option<String>,
        /// Never refresh tokens (isolated copy of a live state: refresh
        /// would rotate the single-use token the real daemon owns)
        #[arg(long = "no-refresh")]
        no_refresh: bool,
    },
    /// Install/status/remove the headless daemon user unit
    Autostart {
        #[command(subcommand)]
        command: AutostartCommand,
    },
    /// Legacy local-only registration (requires --yes)
    Register {
        /// Explicitly confirm the local state change
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        json: bool,
        /// Isolated config dir (state/lock/dedupe/approvals) for tests
        #[arg(long = "config-dir")]
        config_dir: Option<String>,
        /// Isolated device.json state file
        #[arg(long)]
        state: Option<String>,
    },
}

#[derive(Subcommand)]
enum AutostartCommand {
    /// Write the autostart entry (systemd user unit; runit on Android)
    Install {
        #[arg(long)]
        json: bool,
        /// Allowlisted root pinned in the unit, repeatable
        #[arg(long = "workspace")]
        workspaces: Vec<String>,
        #[arg(long = "config-dir")]
        config_dir: Option<String>,
    },
    /// Report installed/enabled without secrets
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Remove the unit and its enable symlink
    Remove {
        #[arg(long)]
        json: bool,
    },
}

// -- shared helpers (Python cli.py counterparts) ------------------------------

/// One deterministic JSON line: sorted keys, UTF-8 kept, no raw error text.
fn json_line(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_string())
}

fn print_value(value: &Value, as_json: bool) {
    match value {
        Value::String(text) if !as_json => println!("{text}"),
        _ => println!("{}", json_line(value)),
    }
}

/// Parse `host:port`; reject anything that is not an explicit bind.
fn parse_bind(value: &str) -> Result<(String, u16), ()> {
    let (host, raw_port) = value.rsplit_once(':').ok_or(())?;
    let port: u16 = raw_port.parse().map_err(|_| ())?;
    if host.is_empty() {
        return Err(());
    }
    Ok((host.to_string(), port))
}

/// Parse `key=value` CLI arguments; JSON literals keep their type.
fn parse_tool_args(items: &[String]) -> Result<Map<String, Value>, ()> {
    let mut args = Map::new();
    for item in items {
        let (key, raw) = item.split_once('=').ok_or(())?;
        if key.is_empty() {
            return Err(());
        }
        let value =
            serde_json::from_str::<Value>(raw).unwrap_or_else(|_| Value::String(raw.to_string()));
        args.insert(key.to_string(), value);
    }
    Ok(args)
}

/// Replace this process with `program args...` (true pass-through).
/// Only returns on failure, with a fixed secret-free line.
fn exec_program(program: &str, args: &[String]) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let _err = std::process::Command::new(program).args(args).exec();
        eprintln!("error: engine unavailable");
        1
    }
    #[cfg(not(unix))]
    {
        match std::process::Command::new(program).args(args).status() {
            Ok(status) => status.code().unwrap_or(1),
            Err(_) => {
                eprintln!("error: engine unavailable");
                1
            }
        }
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}

// -- command handlers ----------------------------------------------------------

fn cmd_exec(args: ExecArgs) -> i32 {
    if args.prompt.trim().is_empty() {
        eprintln!("error: a prompt is required");
        return 1;
    }
    if EngineKind::parse(&args.engine).is_none() {
        eprintln!("error: engine unavailable");
        return 1;
    }
    let _ = args.text;
    let mut req = ChatRequest::user_prompt(args.prompt);
    req.model = args.model;
    req.stream = true;
    req.engine = Some(args.engine);
    wiring::run_exec(req, args.json)
}

fn cmd_doctor() -> i32 {
    let router = wiring::router();
    let health: std::collections::HashMap<String, Health> = runtime()
        .block_on(router.health_all())
        .into_iter()
        .collect();
    for line in
        doctor_report_with(&|cred| health.get(cred.name()).cloned().unwrap_or_else(Health::ok))
    {
        println!("{line}");
    }
    0
}

fn cmd_route(args: RouteArgs) -> i32 {
    let Some(prompt) = args.prompt.filter(|p| !p.trim().is_empty()) else {
        eprintln!("error: a prompt is required");
        return 1;
    };
    let _ = args.explain; // Python always explains; the flag is accepted.
    let mut req = ChatRequest::user_prompt(prompt);
    req.stream = false;
    match RouteDecision::canonical().explain(&req) {
        Ok(line) => {
            println!("{line}");
            0
        }
        Err(err) => {
            eprintln!("error: {}", err.safe_message());
            1
        }
    }
}

fn cmd_serve(args: ServeArgs) -> i32 {
    if args.acp {
        let mut argv = vec!["acp".to_string()];
        argv.extend(args.passthrough);
        return exec_program("muse", &argv);
    }
    if args.mcp {
        let server =
            bridge_server::McpServer::with_backend(wiring::tool_backend(), wiring::hooks());
        return match runtime().block_on(async {
            // Sliding hatch_sess renewal: auth/check-only, ~6h, zero
            // tokens (MUSE_BRIDGE_COOKIE_REFRESH_HOURS=0 disables).
            let _keepalive = bridge_protocol::spawn_cookie_keepalive();
            bridge_server::serve_mcp_stdio(&server).await
        }) {
            Ok(()) => 0,
            Err(_) => {
                eprintln!("error: internal error");
                1
            }
        };
    }
    let bind = args.http.unwrap_or_else(|| DEFAULT_BIND.to_string());
    let Ok((host, port)) = parse_bind(&bind) else {
        eprintln!("error: invalid bind address");
        return 1;
    };
    let Some(addr) = format!("{host}:{port}")
        .to_socket_addrs()
        .ok()
        .and_then(|mut addrs| addrs.next())
    else {
        eprintln!("error: invalid bind address");
        return 1;
    };
    if !addr.ip().is_loopback() {
        eprintln!("error: http surface is loopback-only (127.0.0.1:8765)");
        return 1;
    }
    match runtime().block_on(wiring::serve_http(addr)) {
        Ok(()) => 0,
        Err(_) => {
            eprintln!("error: engine unavailable");
            1
        }
    }
}

fn default_inbox_db() -> PathBuf {
    bridge_core::config::config_dir().join("inbox.json")
}

fn open_inbox(
    db: Option<PathBuf>,
    audit: &Option<PathBuf>,
) -> Result<bridge_acp_inbox::inbox::Inbox, String> {
    let db = db.unwrap_or_else(default_inbox_db);
    if let Some(parent) = db.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match audit {
        Some(path) => bridge_acp_inbox::inbox::Inbox::open_with_audit(
            &db,
            std::sync::Arc::new(bridge_acp_inbox::audit::FileAudit::new(path)),
        ),
        None => bridge_acp_inbox::inbox::Inbox::open(&db),
    }
    .map_err(|e| e.to_string())
}

/// ACP agent server for Zed/JetBrains over stdio, backed by the real
/// Muse router (never the echo smoke handler). stdout is protocol
/// frames only.
fn cmd_acp(args: AcpArgs) -> i32 {
    use bridge_acp_inbox::acp::{AcpServer, DelegatingHandler, PromptHandler};
    use bridge_acp_inbox::audit::{AuditSink, FileAudit};
    use bridge_acp_inbox::tools::PermissionMode;
    let Some(mode) = PermissionMode::parse(&args.mode) else {
        eprintln!("error: bad --mode");
        return 1;
    };
    let audit: Option<std::sync::Arc<dyn AuditSink>> = args
        .audit
        .as_ref()
        .map(|path| std::sync::Arc::new(FileAudit::new(path)) as std::sync::Arc<dyn AuditSink>);
    let handler: Box<dyn PromptHandler> = match &args.inbox {
        Some(db) => match open_inbox(Some(db.clone()), &args.audit) {
            Ok(inbox) => Box::new(DelegatingHandler {
                inner: Box::new(wiring::MusePromptHandler),
                inbox: std::sync::Arc::new(inbox),
                self_agent: args.agent.clone(),
            }),
            Err(reason) => {
                eprintln!("error: {reason}");
                return 1;
            }
        },
        None => Box::new(wiring::MusePromptHandler),
    };
    // Cookie keep-alive needs a tokio runtime; ACP itself is sync stdio.
    std::thread::spawn(|| {
        if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            rt.block_on(async {
                if let Some(handle) = bridge_protocol::spawn_cookie_keepalive() {
                    let _ = handle.await;
                }
            });
        }
    });
    let mut server =
        AcpServer::new(std::io::stdin(), std::io::stdout(), handler).with_default_mode(mode);
    if let Some(audit) = audit {
        server = server.with_audit(audit);
    }
    server.run();
    0
}

/// Async delegation inbox CLI over the same store the ACP
/// `delegate ...` prompt writes to. Lease tokens print only on
/// claim (the claimer needs them); list never returns tokens.
fn cmd_inbox(db: Option<PathBuf>, audit: Option<PathBuf>, command: InboxCommand) -> i32 {
    let inbox = match open_inbox(db, &audit) {
        Ok(inbox) => inbox,
        Err(reason) => {
            eprintln!("error: {reason}");
            return 1;
        }
    };
    let out: Result<Value, String> = (|| {
        Ok(match command {
            InboxCommand::Enqueue {
                from,
                to,
                key,
                payload,
            } => serde_json::to_value(
                inbox
                    .enqueue(&key, &from, &to, &payload)
                    .map_err(|e| e.to_string())?,
            )
            .unwrap_or(Value::Null),
            InboxCommand::Claim { agent, ttl, max } => {
                serde_json::to_value(inbox.claim(&agent, ttl, max).map_err(|e| e.to_string())?)
                    .unwrap_or(Value::Null)
            }
            InboxCommand::Ack { id, token } => {
                inbox.ack(&id, &token).map_err(|e| e.to_string())?;
                json!({ "ok": true })
            }
            InboxCommand::Nack {
                id,
                token,
                delay,
                error,
            } => {
                let status = inbox
                    .nack(&id, &token, delay, error.as_deref())
                    .map_err(|e| e.to_string())?;
                json!({ "ok": true, "status": status })
            }
            InboxCommand::List { agent } => json!(inbox
                .list(agent.as_deref(), None)
                .iter()
                .map(|m| json!({
                    "id": m.id, "from": m.from_agent, "to": m.to_agent,
                    "status": m.status, "attempts": m.attempts,
                    "idempotency_key": m.idempotency_key
                }))
                .collect::<Vec<_>>()),
            InboxCommand::Stats => serde_json::to_value(inbox.stats()).unwrap_or(Value::Null),
        })
    })();
    match out {
        Ok(value) => {
            println!("{}", json_line(&value));
            0
        }
        Err(reason) => {
            eprintln!("error: {reason}");
            1
        }
    }
}

/// Local key management over the same hash-only store the HTTP
/// surface reads. This is how the first key is created without an
/// admin key; `/admin/keys` covers the same operations over HTTP
/// once `MUSE2API_ADMIN_KEY` is set. Plaintext prints exactly once.
fn cmd_keys(command: KeysCommand) -> i32 {
    let store = match bridge_server::ClientKeyStore::from_env() {
        Ok(store) => store,
        Err(reason) => {
            eprintln!("error: {reason}");
            return 1;
        }
    };
    let now = bridge_server::client_keys::now_secs();
    match command {
        KeysCommand::Create {
            name,
            daily_limit,
            scopes,
            json,
        } => {
            let scopes = scopes
                .map(|s| s.split(',').map(str::to_string).collect())
                .unwrap_or_default();
            match store.create(&name, scopes, daily_limit) {
                Ok((key, plaintext)) => {
                    eprintln!("store this key now: it is shown exactly once");
                    if json {
                        println!("{}", json_line(&json!({"key": key, "api_key": plaintext})));
                    } else {
                        println!("{plaintext}");
                        eprintln!(
                            "id={} name={} prefix={}",
                            key["id"].as_str().unwrap_or("-"),
                            key["name"].as_str().unwrap_or("-"),
                            key["prefix"].as_str().unwrap_or("-"),
                        );
                    }
                    0
                }
                Err(reason) => {
                    eprintln!("error: {reason}");
                    1
                }
            }
        }
        KeysCommand::List { json } => {
            let data = store.list_public(now);
            if json {
                println!("{}", json_line(&json!({ "data": data })));
            } else if data.is_empty() {
                println!("no client keys");
            } else {
                for key in &data {
                    println!(
                        "{} {} {} revoked={} today={}/{} total={}",
                        key["id"].as_str().unwrap_or("-"),
                        key["prefix"].as_str().unwrap_or("-"),
                        key["name"].as_str().unwrap_or("-"),
                        key["revoked"],
                        key["usage"]["requests_today"],
                        key["usage"]["daily_limit"],
                        key["usage"]["total_requests"],
                    );
                }
            }
            0
        }
        KeysCommand::Usage { json } => {
            let usage = store.usage_public(now);
            if json {
                println!("{}", json_line(&usage));
            } else {
                for row in usage["data"].as_array().cloned().unwrap_or_default() {
                    println!(
                        "{} {} today={} errors_today={} total={} remaining={}",
                        row["key_id"].as_str().unwrap_or("-"),
                        row["name"].as_str().unwrap_or("-"),
                        row["usage"]["requests_today"],
                        row["usage"]["errors_today"],
                        row["usage"]["total_requests"],
                        row["usage"]["remaining_today"],
                    );
                }
            }
            0
        }
        KeysCommand::Revoke { id } => match store.update(&id, None, Some(true), None, None) {
            Ok(Some(_)) => {
                println!("revoked {id}");
                0
            }
            Ok(None) => {
                eprintln!("error: key not found");
                1
            }
            Err(reason) => {
                eprintln!("error: {reason}");
                1
            }
        },
        KeysCommand::Delete { id } => match store.delete(&id) {
            Ok(true) => {
                println!("deleted {id}");
                0
            }
            Ok(false) => {
                eprintln!("error: key not found");
                1
            }
            Err(reason) => {
                eprintln!("error: {reason}");
                1
            }
        },
    }
}

fn cmd_chat(args: ChatArgs) -> i32 {
    let pro = args.pro || std::env::var("MUSE_TUI_PRO").as_deref() == Ok("1");
    if pro {
        return wiring::run_pro_tui();
    }
    let name = args.engine.as_deref().unwrap_or("noise");
    if name == "official" {
        // Muse Code uses a Meta account — explicit opt-in only.
        return exec_program("muse", &args.passthrough);
    }
    if name == "noise" || name == "muse" {
        return wiring::run_pro_tui();
    }
    if EngineKind::parse(name).is_none() && name != "muse" {
        eprintln!("error: engine unavailable");
        return 1;
    }
    wiring::run_repl(if name == "muse" { "noise" } else { name })
}

/// Trace value aliases (cli.py choices): on/true/1/yes enable,
/// off/false/0/no disable, status/None only reads.
fn trace_value_enabled(value: Option<&str>) -> Option<bool> {
    match value {
        None | Some("status") => None,
        Some("on" | "true" | "1" | "yes") => Some(true),
        Some(_) => Some(false),
    }
}

fn cmd_trace(args: TraceArgs) -> i32 {
    let result = match trace_value_enabled(args.value.as_deref()) {
        None => json!({"enabled": bridge_core::trace_enabled()}),
        Some(enabled) => match bridge_core::set_trace_enabled(enabled) {
            Ok(result) => result,
            Err(_) => {
                eprintln!("error: trace_config_write_failed");
                return 1;
            }
        },
    };
    if args.json {
        println!("{}", json_line(&result));
    } else {
        let on = result
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        println!("trace: {}", if on { "on" } else { "off" });
    }
    0
}

fn cmd_tool(command: ToolCommand) -> i32 {
    match command {
        ToolCommand::List { json } => {
            for spec in bridge_server::tool_specs() {
                if json {
                    println!(
                        "{}",
                        json_line(&json!({
                            "name": spec.name,
                            "description": spec.description,
                            "input_schema": spec.input_schema,
                        }))
                    );
                } else {
                    println!("{}\t{}", spec.name, spec.description);
                }
            }
            0
        }
        ToolCommand::Call { name, arg, json } => {
            if !bridge_server::tool_names().contains(&name.as_str()) {
                eprintln!("error: unknown tool");
                return 1;
            }
            let Ok(call_args) = parse_tool_args(&arg) else {
                eprintln!("error: invalid arguments");
                return 1;
            };
            let registry =
                bridge_server::build_tool_registry(wiring::tool_backend(), wiring::hooks());
            match runtime().block_on(registry.call(&name, Value::Object(call_args))) {
                Ok(result) => {
                    print_value(&result, json);
                    0
                }
                Err(_) => {
                    // Fixed message: an adapter failure must not carry text.
                    eprintln!("error: tool call failed");
                    1
                }
            }
        }
    }
}

fn cmd_hook(command: HookCommand) -> i32 {
    cmd_hook_with(&wiring::hooks(), command)
}

fn cmd_hook_with(hooks: &bridge_server::Hooks, command: HookCommand) -> i32 {
    match command {
        HookCommand::List { json } => {
            for phase in bridge_server::HOOK_PHASES {
                let parsed = bridge_server::HookPhase::parse(phase).expect("known phase");
                let names = hooks.names(parsed);
                if json {
                    println!("{}", json_line(&json!({"phase": phase, "names": names})));
                } else if names.is_empty() {
                    println!("{phase}: (none)");
                } else {
                    println!("{phase}: {}", names.join(", "));
                }
            }
            0
        }
    }
}

fn cmd_automation(command: AutomationCommand) -> i32 {
    cmd_automation_with(&wiring::automation_store(), command)
}

fn cmd_automation_with(store: &bridge_server::AutomationStore, command: AutomationCommand) -> i32 {
    match command {
        AutomationCommand::List { json } => {
            for record in store.list() {
                print_value(&record.to_json(), json);
            }
            0
        }
        AutomationCommand::Add {
            name,
            command,
            due_at,
            interval,
            json,
        } => match store.add(&name, &command, due_at, interval, true) {
            Ok(record) => {
                print_value(&record.to_json(), json);
                0
            }
            Err(_) => {
                eprintln!("error: invalid automation");
                1
            }
        },
        AutomationCommand::Run { now, json } => {
            for record in runtime().block_on(store.run_due(now)) {
                print_value(&record, json);
            }
            0
        }
    }
}

fn device_paths(
    config_dir: &Option<String>,
    state: &Option<String>,
) -> bridge_device::host::DevicePaths {
    bridge_device::host::DevicePaths::resolve(
        config_dir.as_deref().map(std::path::Path::new),
        state.as_deref().map(std::path::Path::new),
    )
}

/// Read a verification code without echo (termios), never via argv/log.
fn read_otp_no_echo() -> Option<String> {
    use std::io::IsTerminal;
    eprint!("verification code: ");
    let _ = std::io::stderr().flush();
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        // tcgetattr/tcsetattr via libc symbols; restore on every path.
        #[repr(C)]
        struct Termios {
            c_iflag: u32,
            c_oflag: u32,
            c_cflag: u32,
            c_lflag: u32,
            c_line: u8,
            c_cc: [u8; 32],
            c_ispeed: u32,
            c_ospeed: u32,
        }
        extern "C" {
            fn tcgetattr(fd: i32, termios: *mut Termios) -> i32;
            fn tcsetattr(fd: i32, action: i32, termios: *const Termios) -> i32;
        }
        unsafe {
            let mut original = Termios {
                c_iflag: 0,
                c_oflag: 0,
                c_cflag: 0,
                c_lflag: 0,
                c_line: 0,
                c_cc: [0; 32],
                c_ispeed: 0,
                c_ospeed: 0,
            };
            if tcgetattr(0, &mut original) == 0 {
                let quiet = Termios {
                    c_iflag: original.c_iflag,
                    c_oflag: original.c_oflag,
                    c_cflag: original.c_cflag,
                    c_lflag: original.c_lflag & !0o10, // ECHO
                    c_line: original.c_line,
                    c_cc: original.c_cc,
                    c_ispeed: original.c_ispeed,
                    c_ospeed: original.c_ospeed,
                };
                tcsetattr(0, 0, &quiet);
                let mut line = String::new();
                let read = stdin.lock().read_line(&mut line);
                tcsetattr(0, 0, &original);
                eprintln!();
                return read.ok().map(|_| line);
            }
        }
    }
    let mut line = String::new();
    stdin.lock().read_line(&mut line).ok().map(|_| line)
}

#[cfg(target_os = "android")]
const AUTOSTART_INSTALL_HINTS: &[&str] = &["sv status \"$PREFIX/var/service/muse-cli-bridge\""];
#[cfg(not(target_os = "android"))]
const AUTOSTART_INSTALL_HINTS: &[&str] = &[
    "systemctl --user daemon-reload",
    "systemctl --user enable --now muse-cli-bridge.service",
];
#[cfg(target_os = "android")]
const AUTOSTART_REMOVE_HINTS: &[&str] = &[];
#[cfg(not(target_os = "android"))]
const AUTOSTART_REMOVE_HINTS: &[&str] = &[
    "systemctl --user disable --now muse-cli-bridge.service",
    "systemctl --user daemon-reload",
];

fn cmd_device(command: DeviceCommand) -> i32 {
    use bridge_device::host;
    match command {
        DeviceCommand::Mode {
            mode,
            json,
            config_dir,
            state,
        } => {
            let paths = device_paths(&config_dir, &state);
            let result = match mode {
                None => Ok(bridge_core::load_approval_mode_from(&paths.approval_mode)),
                Some(requested) => {
                    bridge_core::save_approval_mode_to(&paths.approval_mode, &requested)
                }
            };
            match result {
                Ok(mode) => {
                    print_value(&json!({"mode": mode.as_str()}), json);
                    0
                }
                Err(err) => {
                    eprintln!("error: {}", err.safe_code());
                    1
                }
            }
        }
        DeviceCommand::Approvals {
            json,
            config_dir,
            state,
        } => {
            let paths = device_paths(&config_dir, &state);
            let pending = host::approval_workflow(&paths).pending_approvals();
            if json {
                println!("{}", json_line(&Value::Array(pending)));
            } else if pending.is_empty() {
                println!("no pending device approvals");
            } else {
                for item in &pending {
                    println!(
                        "{}  {}",
                        item["approval_id"].as_str().unwrap_or_default(),
                        item["action"].as_str().unwrap_or_default()
                    );
                    println!("    {}", item["detail"].as_str().unwrap_or_default());
                }
            }
            0
        }
        DeviceCommand::Approve {
            approval_id,
            yes,
            no,
            json,
            config_dir,
            state,
        } => {
            let paths = device_paths(&config_dir, &state);
            cmd_device_approve(&paths, &approval_id, yes, no, json)
        }
        DeviceCommand::Daemon {
            workspaces,
            once,
            config_dir,
            state,
            node_id,
            display_name,
            no_refresh,
        } => {
            if workspaces.iter().any(|item| item.trim().is_empty()) {
                eprintln!("error: invalid workspace");
                return 1;
            }
            let paths = device_paths(&config_dir, &state);
            let options = host::DaemonOptions {
                workspaces: workspaces.iter().map(PathBuf::from).collect(),
                once,
                node_id,
                display_name,
                no_refresh,
                gateway_url: None,
            };
            match runtime().block_on(host::run_daemon(&paths, options)) {
                Ok(()) => 0,
                Err("not_enrolled") => {
                    eprintln!(
                        "error: device is not enrolled; \
                               run `device enroll --contact EMAIL`"
                    );
                    1
                }
                Err(code) => {
                    eprintln!("error: {code}");
                    1
                }
            }
        }
        DeviceCommand::Status {
            json,
            config_dir,
            state,
        } => {
            let paths = device_paths(&config_dir, &state);
            print_value(&host::device_status(&paths), json);
            0
        }
        DeviceCommand::Refresh {
            json,
            config_dir,
            state,
        } => {
            let paths = device_paths(&config_dir, &state);
            match runtime().block_on(paths.auth().refresh()) {
                Ok(result) => {
                    // Whitelist: no token/id from a collaborator is echoed.
                    let clean = json!({
                        "status": result["status"].as_str()
                            .filter(|s| !s.is_empty() && s.len() <= 32
                                && s.chars().all(|c| c.is_ascii_lowercase()
                                    || c.is_ascii_digit() || c == '_'))
                            .unwrap_or("refreshed"),
                        "enrolled": result["enrolled"].as_bool().unwrap_or(false),
                        "message": "device token refreshed",
                    });
                    if json {
                        println!("{}", json_line(&clean));
                    } else {
                        println!("device token refreshed");
                    }
                    0
                }
                Err(err) => {
                    eprintln!("error: {}", err.0);
                    1
                }
            }
        }
        DeviceCommand::Enroll {
            contact,
            json,
            config_dir,
            state,
        } => {
            let paths = device_paths(&config_dir, &state);
            let otp = if contact.is_none() {
                match read_otp_no_echo() {
                    Some(code) if !code.trim().is_empty() => Some(code),
                    _ => {
                        eprintln!("error: verification code required");
                        return 1;
                    }
                }
            } else {
                None
            };
            let result =
                runtime().block_on(paths.auth().enroll(contact.as_deref(), otp.as_deref()));
            match result {
                Ok(result) => {
                    print_value(&result, json);
                    0
                }
                Err(_) => {
                    eprintln!("error: device enrolment failed");
                    1
                }
            }
        }
        DeviceCommand::Autostart { command } => {
            let (result, json, commands): (Result<Value, &'static str>, bool, &[&str]) =
                match command {
                    AutostartCommand::Install {
                        json,
                        workspaces,
                        config_dir,
                    } => {
                        let paths = device_paths(&config_dir, &None);
                        let executable = std::env::current_exe()
                            .unwrap_or_else(|_| PathBuf::from("muse-cli-bridge"));
                        let roots: Vec<PathBuf> = workspaces.iter().map(PathBuf::from).collect();
                        (
                            host::autostart_install(&paths, &executable, &roots),
                            json,
                            AUTOSTART_INSTALL_HINTS,
                        )
                    }
                    AutostartCommand::Status { json } => (Ok(host::autostart_status()), json, &[]),
                    AutostartCommand::Remove { json } => (
                        host::autostart_remove(),
                        json,
                        AUTOSTART_REMOVE_HINTS,
                    ),
                };
            match result {
                Ok(value) => {
                    print_value(&value, json);
                    for command in commands {
                        if json {
                            eprintln!("{command}");
                        } else {
                            println!("{command}");
                        }
                    }
                    0
                }
                Err(code) => {
                    eprintln!("error: autostart {}", code.replace('_', " "));
                    1
                }
            }
        }
        DeviceCommand::Register {
            yes,
            json,
            config_dir,
            state,
        } => {
            let paths = device_paths(&config_dir, &state);
            let result = host::device_register(&paths, yes);
            if result["status"].as_str() == Some("confirmation_required") {
                eprintln!(
                    "error: device registration requires --yes; \
                           nothing was changed"
                );
            }
            let failed = result["status"].as_str() == Some("registration_failed");
            print_value(&result, json);
            if failed {
                1
            } else {
                0
            }
        }
    }
}

fn cmd_device_approve(
    paths: &bridge_device::host::DevicePaths,
    approval_id: &str,
    yes: bool,
    no: bool,
    json: bool,
) -> i32 {
    if approval_id.trim().is_empty() {
        eprintln!("error: unknown approval");
        return 1;
    }
    let decision = if yes {
        "yes"
    } else if no {
        "no"
    } else if json {
        eprintln!("error: --yes or --no is required with --json");
        return 1;
    } else {
        eprint!("approve this action? [y/N]: ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        if std::io::stdin().lock().read_line(&mut line).is_err() {
            eprintln!("error: could not read approval decision");
            return 1;
        }
        if matches!(line.trim().to_lowercase().as_str(), "y" | "yes" | "approve") {
            "yes"
        } else {
            "no"
        }
    };
    let workflow = bridge_device::host::approval_workflow(paths);
    let pending = workflow.pending_approvals();
    let Some(item) = pending
        .iter()
        .find(|item| item["approval_id"].as_str() == Some(approval_id))
    else {
        eprintln!("error: unknown approval");
        return 1;
    };
    if !json {
        eprintln!(
            "{}: {}",
            approval_id,
            item["detail"].as_str().unwrap_or_default()
        );
    }
    match workflow.approve(approval_id, decision) {
        Ok(result) => {
            let status = result["status"].as_str().unwrap_or_default().to_string();
            print_value(&result, json);
            if status == "approved" || status == "denied" {
                0
            } else {
                1
            }
        }
        Err(_) => {
            eprintln!("error: unknown approval");
            1
        }
    }
}

fn run(cli: Cli) -> i32 {
    match cli.command {
        Command::Exec(args) => cmd_exec(args),
        Command::Doctor => cmd_doctor(),
        Command::Route(args) => cmd_route(args),
        Command::Serve(args) => cmd_serve(args),
        Command::Chat(args) | Command::Tui(args) => cmd_chat(args),
        Command::Trace(args) => cmd_trace(args),
        Command::Tool { command } => cmd_tool(command),
        Command::Hook { command } => cmd_hook(command),
        Command::Automation { command } => cmd_automation(command),
        Command::Bridge => wiring::run_bridge_stdio(),
        Command::Keys { command } => cmd_keys(command),
        Command::Acp(args) => cmd_acp(args),
        Command::Inbox { db, audit, command } => cmd_inbox(db, audit, command),
        Command::Device { command } => cmd_device(command),
    }
}

fn main() {
    bridge_core::install_tls_crypto_provider();
    // Die quietly on EPIPE like a normal Unix filter (`tool list | head`)
    // instead of panicking inside println!.
    #[cfg(unix)]
    unsafe {
        extern "C" {
            fn signal(signum: i32, handler: usize) -> usize;
        }
        signal(13, 0); // SIGPIPE, SIG_DFL
    }
    std::process::exit(run(Cli::parse()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(argv: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("muse-cli-bridge").chain(argv.iter().copied()))
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn full_surface_parses() {
        // Every command in the parity contract parses.
        for argv in [
            vec!["exec", "oi"],
            vec![
                "exec", "oi", "--engine", "official", "--model", "m", "--json",
            ],
            vec!["doctor"],
            vec!["route", "--explain", "refactor"],
            vec!["serve"],
            vec!["serve", "--http"],
            vec!["serve", "--http", "127.0.0.1:9000"],
            vec!["serve", "--mcp"],
            vec!["serve", "--acp", "--", "--flag"],
            vec!["chat"],
            vec!["tui", "--engine", "noise", "--pro"],
            vec!["trace"],
            vec!["trace", "on", "--json"],
            vec!["tool", "list", "--json"],
            vec!["tool", "call", "muse_status", "a=1"],
            vec!["hook", "list"],
            vec!["automation", "list"],
            vec!["automation", "add", "n", "cmd", "--interval", "60"],
            vec!["automation", "run", "--now", "1.5"],
            vec!["device", "status", "--json"],
            vec!["device", "refresh"],
            vec!["device", "mode"],
            vec!["device", "mode", "auto", "--json"],
            vec!["device", "enroll", "--contact", "a@b.c"],
            vec!["device", "approvals"],
            vec!["device", "approve", "apr-1", "--yes"],
            vec!["device", "daemon", "--workspace", "/tmp", "--once"],
            vec!["device", "autostart", "install"],
            vec!["device", "autostart", "status", "--json"],
            vec!["device", "autostart", "remove"],
            vec!["device", "register", "--yes"],
        ] {
            assert!(parse(&argv).is_ok(), "{argv:?}");
        }
    }

    #[test]
    fn conflicting_flags_are_rejected() {
        assert!(parse(&["exec", "oi", "--json", "--text"]).is_err());
        assert!(parse(&["serve", "--mcp", "--acp"]).is_err());
        assert!(parse(&["device", "approve", "apr-1", "--yes", "--no"]).is_err());
        assert!(parse(&["trace", "maybe"]).is_err());
        assert!(parse(&[]).is_err());
    }

    #[test]
    fn serve_http_defaults_to_loopback_bind() {
        let cli = parse(&["serve", "--http"]).unwrap();
        match cli.command {
            Command::Serve(args) => assert_eq!(args.http.as_deref(), Some(DEFAULT_BIND)),
            _ => panic!("serve"),
        }
        assert_eq!(parse_bind(DEFAULT_BIND), Ok(("127.0.0.1".into(), 8765)));
        assert!(parse_bind("nope").is_err());
        assert!(parse_bind(":8765").is_err());
        assert!(parse_bind("127.0.0.1:99999").is_err());
    }

    #[test]
    fn tool_args_keep_json_types() {
        // Port of test_tool_call_parses_key_value_arguments (parser half).
        let args = parse_tool_args(&[
            "message=oi".into(),
            "count=3".into(),
            "flag=true".into(),
            "raw=hello world".into(),
        ])
        .unwrap();
        assert_eq!(args["message"], json!("oi"));
        assert_eq!(args["count"], json!(3));
        assert_eq!(args["flag"], json!(true));
        assert!(parse_tool_args(&["no-equals".into()]).is_err());
        assert!(parse_tool_args(&["=x".into()]).is_err());
    }

    #[test]
    fn chunk_frame_never_echoes_error_data() {
        let mut chunk = bridge_core::Chunk::new(bridge_core::models::ChunkKind::Error);
        chunk.text = "cookie=hatch_sess=x".into();
        chunk.data = json!({"token": "x"});
        let frame = wiring::chunk_frame(&chunk);
        assert_eq!(
            frame,
            json!({"kind": "error", "text": "engine error", "data": {}})
        );
        let ok = wiring::chunk_frame(&bridge_core::Chunk::final_text("oi"));
        assert_eq!(ok["kind"], json!("final"));
    }

    #[test]
    fn route_and_doctor_are_real() {
        // route --explain over canonical descriptors + operator policy.
        assert_eq!(
            cmd_route(RouteArgs {
                prompt: Some("refactor this function".into()),
                explain: true,
            }),
            0
        );
        assert_eq!(
            cmd_route(RouteArgs {
                prompt: None,
                explain: true,
            }),
            1
        );
        assert_eq!(cmd_doctor(), 0);
    }
    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("muse-cli-bridge-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn help_lists_every_leaf_command() {
        let mut cmd = Cli::command();
        let help = cmd.render_long_help().to_string();
        for name in [
            "exec",
            "doctor",
            "route",
            "serve",
            "chat",
            "tui",
            "trace",
            "tool",
            "hook",
            "automation",
            "device",
        ] {
            assert!(help.contains(name), "top help missing {name}: {help}");
        }
        assert!(
            !help.lines().any(|l| l.trim_start().starts_with("bridge ")),
            "hidden bridge stays hidden: {help}"
        );
        let sub_help = |path: &[&str]| -> String {
            let mut cmd = Cli::command();
            for name in path {
                cmd = cmd.find_subcommand_mut(name).unwrap().clone();
            }
            cmd.render_long_help().to_string()
        };
        let tool = sub_help(&["tool"]);
        assert!(tool.contains("list") && tool.contains("call"), "{tool}");
        assert!(sub_help(&["hook"]).contains("list"));
        let automation = sub_help(&["automation"]);
        for name in ["list", "add", "run"] {
            assert!(automation.contains(name), "{automation}");
        }
        let device = sub_help(&["device"]);
        for name in [
            "status",
            "refresh",
            "mode",
            "enroll",
            "approvals",
            "approve",
            "daemon",
            "autostart",
            "register",
        ] {
            assert!(
                device.contains(name),
                "device help missing {name}: {device}"
            );
        }
        let autostart = sub_help(&["device", "autostart"]);
        for name in ["install", "status", "remove"] {
            assert!(autostart.contains(name), "{autostart}");
        }
        let mode = sub_help(&["device", "mode"]);
        for name in ["on-request", "trusted", "auto"] {
            assert!(mode.contains(name), "{mode}");
        }
        let serve = sub_help(&["serve"]);
        for flag in ["--http", "--mcp", "--acp", "127.0.0.1:8765"] {
            assert!(serve.contains(flag), "{serve}");
        }
        let exec = sub_help(&["exec"]);
        for flag in ["--engine", "--model", "--json", "--text"] {
            assert!(exec.contains(flag), "{exec}");
        }
        // --help is a display request, not an error exit.
        match parse(&["--help"]) {
            Err(err) => assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp),
            Ok(_) => panic!("--help must not parse as a command"),
        }
    }

    #[test]
    fn missing_and_unknown_arguments_are_rejected() {
        for argv in [
            vec!["bogus"],
            vec!["exec"],
            vec!["tool"],
            vec!["tool", "call"],
            vec!["hook"],
            vec!["automation", "add", "only-name"],
            vec!["device"],
            vec!["device", "approve"],
            vec!["device", "autostart"],
            vec!["doctor", "extra"],
            vec!["exec", "oi", "--bogus"],
        ] {
            assert!(parse(&argv).is_err(), "{argv:?}");
        }
    }

    #[test]
    fn exec_defaults_and_fixed_errors() {
        let cli = parse(&["exec", "oi"]).unwrap();
        match cli.command {
            Command::Exec(args) => {
                assert_eq!(args.engine, "noise");
                assert!(!args.json && !args.text);
                assert!(args.model.is_none());
            }
            _ => panic!("exec"),
        }
        let mk = |prompt: &str, engine: &str| ExecArgs {
            prompt: prompt.into(),
            engine: engine.into(),
            model: None,
            json: false,
            text: false,
        };
        assert_eq!(cmd_exec(mk("", "noise")), 1);
        assert_eq!(cmd_exec(mk("   ", "noise")), 1);
        assert_eq!(cmd_exec(mk("oi", "bogus-engine")), 1);
    }

    #[test]
    fn serve_modes_bind_and_acp_passthrough_parse() {
        // Bare serve defaults to loopback HTTP in the handler.
        let cli = parse(&["serve"]).unwrap();
        match cli.command {
            Command::Serve(args) => assert!(args.http.is_none() && !args.mcp && !args.acp),
            _ => panic!("serve"),
        }
        let cli = parse(&["serve", "--http", "127.0.0.1:9000"]).unwrap();
        match cli.command {
            Command::Serve(args) => assert_eq!(args.http.as_deref(), Some("127.0.0.1:9000")),
            _ => panic!("serve"),
        }
        let cli = parse(&["serve", "--acp", "--", "--flag", "value"]).unwrap();
        match cli.command {
            Command::Serve(args) => {
                assert!(args.acp);
                assert_eq!(args.passthrough, vec!["--flag", "value"]);
            }
            _ => panic!("serve"),
        }
        // Invalid bind is a fixed error, exit 1, before any socket.
        for bind in ["nope", ":8765", "127.0.0.1:99999", "256.256.256.256:8765"] {
            let args = ServeArgs {
                http: Some(bind.into()),
                mcp: false,
                acp: false,
                passthrough: vec![],
            };
            assert_eq!(cmd_serve(args), 1, "{bind}");
        }
        assert!(parse(&["serve", "--http", "--mcp"]).is_err());
        // Missing passthrough program: fixed error, exit 1.
        assert_eq!(exec_program("muse-cli-bridge-definitely-missing", &[]), 1);
    }

    #[test]
    fn chat_and_tui_share_handler_and_reject_bad_engine() {
        for argv in [vec!["chat"], vec!["tui"]] {
            assert!(parse(&argv).is_ok());
        }
        let bad = || ChatArgs {
            engine: Some("bogus-engine".into()),
            pro: false,
            passthrough: vec![],
        };
        assert_eq!(cmd_chat(bad()), 1);
        let cli = parse(&["tui", "--engine", "noise", "--pro", "--", "--flag"]).unwrap();
        match cli.command {
            Command::Tui(args) => {
                assert_eq!(args.engine.as_deref(), Some("noise"));
                assert!(args.pro);
                assert_eq!(args.passthrough, vec!["--flag"]);
            }
            _ => panic!("tui"),
        }
    }

    #[test]
    fn trace_aliases_and_status() {
        for value in ["on", "true", "1", "yes"] {
            assert_eq!(trace_value_enabled(Some(value)), Some(true), "{value}");
            assert!(parse(&["trace", value, "--json"]).is_ok());
        }
        for value in ["off", "false", "0", "no"] {
            assert_eq!(trace_value_enabled(Some(value)), Some(false), "{value}");
            assert!(parse(&["trace", value]).is_ok());
        }
        assert_eq!(trace_value_enabled(None), None);
        assert_eq!(trace_value_enabled(Some("status")), None);
        // Status is read-only.
        assert_eq!(
            cmd_trace(TraceArgs {
                value: None,
                json: true
            }),
            0
        );
        assert_eq!(
            cmd_trace(TraceArgs {
                value: Some("status".into()),
                json: false
            }),
            0
        );
    }

    #[test]
    fn route_whitespace_prompt_is_fixed_error() {
        assert_eq!(
            cmd_route(RouteArgs {
                prompt: Some("  ".into()),
                explain: false
            }),
            1
        );
        assert_eq!(
            cmd_route(RouteArgs {
                prompt: Some("refactor".into()),
                explain: false
            }),
            0
        );
    }

    #[test]
    fn tool_list_and_call_fixed_errors() {
        assert_eq!(bridge_server::tool_names().len(), 16);
        assert_eq!(cmd_tool(ToolCommand::List { json: true }), 0);
        assert_eq!(cmd_tool(ToolCommand::List { json: false }), 0);
        assert_eq!(
            cmd_tool(ToolCommand::Call {
                name: "nope".into(),
                arg: vec![],
                json: false
            }),
            1
        );
        assert_eq!(
            cmd_tool(ToolCommand::Call {
                name: "muse_chat".into(),
                arg: vec!["no-equals".into()],
                json: true
            }),
            1
        );
        // JSON literals keep type, incl. nested/object/array/null.
        let args = parse_tool_args(&[
            "n=3".into(),
            "f=1.5".into(),
            "b=false".into(),
            "z=null".into(),
            "o={\"a\":1}".into(),
            "a=[1,2]".into(),
            "s=hello".into(),
        ])
        .unwrap();
        assert_eq!(args["n"], json!(3));
        assert_eq!(args["f"], json!(1.5));
        assert_eq!(args["b"], json!(false));
        assert_eq!(args["z"], Value::Null);
        assert_eq!(args["o"], json!({"a": 1}));
        assert_eq!(args["a"], json!([1, 2]));
        assert_eq!(args["s"], json!("hello"));
    }

    #[test]
    fn hook_list_phases_from_config() {
        let hooks =
            bridge_server::Hooks::from_yaml_str("pre_tool: [a]\npost_tool: b\non_event: [c, d]\n");
        assert_eq!(cmd_hook_with(&hooks, HookCommand::List { json: true }), 0);
        assert_eq!(cmd_hook_with(&hooks, HookCommand::List { json: false }), 0);
        assert_eq!(
            cmd_hook_with(
                &bridge_server::Hooks::empty(),
                HookCommand::List { json: false }
            ),
            0
        );
        assert_eq!(
            hooks.list_json(),
            json!({"pre_tool": ["a"], "post_tool": ["b"], "on_event": ["c", "d"]})
        );
    }

    #[test]
    fn automation_add_list_run_isolated_store() {
        let dir = temp_dir("automation");
        let store = bridge_server::AutomationStore::new(dir.join("automations.jsonl"));
        assert_eq!(
            cmd_automation_with(&store, AutomationCommand::List { json: true }),
            0
        );
        assert_eq!(
            cmd_automation_with(
                &store,
                AutomationCommand::Add {
                    name: "job".into(),
                    command: "true".into(),
                    due_at: Some(100.0),
                    interval: Some(60.0),
                    json: true,
                }
            ),
            0
        );
        // Invalid name/command rejected with fixed error.
        assert_eq!(
            cmd_automation_with(
                &store,
                AutomationCommand::Add {
                    name: "Bad Name".into(),
                    command: "true".into(),
                    due_at: None,
                    interval: None,
                    json: false,
                }
            ),
            1
        );
        let listed = store.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "job");
        assert_eq!(listed[0].due_at, Some(100.0));
        assert_eq!(listed[0].interval, Some(60.0));
        // Not due yet: run is a no-op; due: executes and reschedules.
        assert_eq!(
            cmd_automation_with(
                &store,
                AutomationCommand::Run {
                    now: Some(50.0),
                    json: true
                }
            ),
            0
        );
        assert_eq!(store.list()[0].due_at, Some(100.0));
        assert_eq!(
            cmd_automation_with(
                &store,
                AutomationCommand::Run {
                    now: Some(100.0),
                    json: true
                }
            ),
            0
        );
        assert_eq!(store.list()[0].due_at, Some(160.0));
        assert!(store.list()[0].enabled);
        // Store file is private.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("automations.jsonl"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn device_status_mode_approvals_local_isolated() {
        let dir = temp_dir("device-local");
        let cfg = Some(dir.to_string_lossy().to_string());
        // status: read-only, exit 0 both modes, no state created.
        assert_eq!(
            cmd_device(DeviceCommand::Status {
                json: true,
                config_dir: cfg.clone(),
                state: None
            }),
            0
        );
        assert_eq!(
            cmd_device(DeviceCommand::Status {
                json: false,
                config_dir: cfg.clone(),
                state: None
            }),
            0
        );
        assert!(!dir.join("device.json").exists());
        // mode: default read, set, invalid rejected and unchanged.
        assert_eq!(
            cmd_device(DeviceCommand::Mode {
                mode: None,
                json: true,
                config_dir: cfg.clone(),
                state: None
            }),
            0
        );
        assert_eq!(
            cmd_device(DeviceCommand::Mode {
                mode: Some("trusted".into()),
                json: true,
                config_dir: cfg.clone(),
                state: None
            }),
            0
        );
        let paths = device_paths(&cfg, &None);
        assert_eq!(
            bridge_core::load_approval_mode_from(&paths.approval_mode).as_str(),
            "trusted"
        );
        assert_eq!(
            cmd_device(DeviceCommand::Mode {
                mode: Some("bogus".into()),
                json: true,
                config_dir: cfg.clone(),
                state: None
            }),
            1
        );
        assert_eq!(
            bridge_core::load_approval_mode_from(&paths.approval_mode).as_str(),
            "trusted",
            "invalid mode unchanged"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&paths.approval_mode)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // approvals: empty inbox both modes.
        assert_eq!(
            cmd_device(DeviceCommand::Approvals {
                json: true,
                config_dir: cfg.clone(),
                state: None
            }),
            0
        );
        assert_eq!(
            cmd_device(DeviceCommand::Approvals {
                json: false,
                config_dir: cfg.clone(),
                state: None
            }),
            0
        );
        // approve: unknown id and --json without decision are fixed errors.
        assert_eq!(
            cmd_device(DeviceCommand::Approve {
                approval_id: "apr-nope".into(),
                yes: true,
                no: false,
                json: true,
                config_dir: cfg.clone(),
                state: None
            }),
            1
        );
        assert_eq!(
            cmd_device(DeviceCommand::Approve {
                approval_id: "apr-nope".into(),
                yes: false,
                no: false,
                json: true,
                config_dir: cfg.clone(),
                state: None
            }),
            1
        );
        // Seeded pending: grant binds to the exact id, then inbox empties.
        let workflow = bridge_device::host::approval_workflow(&paths);
        let id = workflow
            .request_approval("device.system.run", "run ls", "fp-1")
            .unwrap();
        assert_eq!(workflow.pending_approvals().len(), 1);
        assert_eq!(
            cmd_device(DeviceCommand::Approvals {
                json: true,
                config_dir: cfg.clone(),
                state: None
            }),
            0
        );
        assert_eq!(
            cmd_device(DeviceCommand::Approve {
                approval_id: id.clone(),
                yes: true,
                no: false,
                json: true,
                config_dir: cfg.clone(),
                state: None
            }),
            0
        );
        assert!(bridge_device::host::approval_workflow(&paths)
            .pending_approvals()
            .is_empty());
        // Replay of the decided id is refused.
        assert_eq!(
            cmd_device(DeviceCommand::Approve {
                approval_id: id,
                yes: true,
                no: false,
                json: true,
                config_dir: cfg.clone(),
                state: None
            }),
            1
        );
        // Deny path.
        let id2 = bridge_device::host::approval_workflow(&paths)
            .request_approval("device.code.write", "write x", "fp-2")
            .unwrap();
        assert_eq!(
            cmd_device(DeviceCommand::Approve {
                approval_id: id2,
                yes: false,
                no: true,
                json: true,
                config_dir: cfg.clone(),
                state: None
            }),
            0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn device_register_refresh_enroll_daemon_autostart_local() {
        let dir = temp_dir("device-rest");
        let cfg = Some(dir.to_string_lossy().to_string());
        // register without --yes: strict no-op, nothing created.
        assert_eq!(
            cmd_device(DeviceCommand::Register {
                yes: false,
                json: true,
                config_dir: cfg.clone(),
                state: None
            }),
            0
        );
        assert!(!dir.join("device.json").exists());
        // register --yes: local state at 0600; second run already_registered.
        assert_eq!(
            cmd_device(DeviceCommand::Register {
                yes: true,
                json: true,
                config_dir: cfg.clone(),
                state: None
            }),
            0
        );
        assert!(dir.join("device.json").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("device.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(
            cmd_device(DeviceCommand::Register {
                yes: true,
                json: false,
                config_dir: cfg.clone(),
                state: None
            }),
            0
        );
        let _ = std::fs::remove_dir_all(&dir);
        // Fresh isolated dir: refresh/enroll/daemon fail fixed, offline.
        let dir = temp_dir("device-offline");
        let cfg = Some(dir.to_string_lossy().to_string());
        assert_eq!(
            cmd_device(DeviceCommand::Refresh {
                json: true,
                config_dir: cfg.clone(),
                state: None
            }),
            1
        );
        assert_eq!(
            cmd_device(DeviceCommand::Enroll {
                contact: Some(String::new()),
                json: true,
                config_dir: cfg.clone(),
                state: None
            }),
            1
        );
        assert_eq!(
            cmd_device(DeviceCommand::Daemon {
                workspaces: vec!["  ".into()],
                once: true,
                config_dir: cfg.clone(),
                state: None,
                node_id: None,
                display_name: None,
                no_refresh: true,
            }),
            1
        );
        assert_eq!(
            cmd_device(DeviceCommand::Daemon {
                workspaces: vec![],
                once: true,
                config_dir: cfg.clone(),
                state: None,
                node_id: None,
                display_name: None,
                no_refresh: true,
            }),
            1,
            "not enrolled"
        );
        let _ = std::fs::remove_dir_all(&dir);
        // autostart status is read-only; install/remove parse (unit file
        // writes are bridge-device host tests, not run against real XDG).
        assert_eq!(
            cmd_device(DeviceCommand::Autostart {
                command: AutostartCommand::Status { json: true }
            }),
            0
        );
        assert!(parse(&[
            "device",
            "autostart",
            "install",
            "--workspace",
            "/tmp",
            "--json"
        ])
        .is_ok());
        assert!(parse(&["device", "autostart", "remove", "--json"]).is_ok());
        // enroll: code is never an argv positional.
        assert!(parse(&["device", "enroll", "123456"]).is_err());
        assert!(parse(&["device", "enroll", "--contact", "a@b.c", "--json"]).is_ok());
    }
    #[test]
    fn device_autostart_install_status_remove_isolated_xdg() {
        let dir = temp_dir("autostart");
        let cfg = temp_dir("autostart-cfg");
        // SAFETY: edition 2021 set_var; only autostart paths read XDG/PREFIX
        // here and the parallel status assertion is exit-code only.
        #[cfg(target_os = "android")]
        let old_home = std::env::var_os("HOME");
        #[cfg(target_os = "android")]
        let home = temp_dir("autostart-home");
        #[cfg(target_os = "android")]
        {
            std::env::set_var("HOME", &home);
            std::env::set_var("PREFIX", &dir);
            std::fs::create_dir_all(dir.join("var/service")).unwrap();
        }
        #[cfg(not(target_os = "android"))]
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        let install = cmd_device(DeviceCommand::Autostart {
            command: AutostartCommand::Install {
                json: true,
                workspaces: vec![cfg.to_string_lossy().to_string()],
                config_dir: Some(cfg.to_string_lossy().to_string()),
            },
        });
        #[cfg(target_os = "android")]
        let unit = dir.join("var/service/muse-cli-bridge/run");
        #[cfg(not(target_os = "android"))]
        let unit = dir.join("systemd/user/muse-cli-bridge.service");
        let unit_text = std::fs::read_to_string(&unit).unwrap_or_default();
        let status = cmd_device(DeviceCommand::Autostart {
            command: AutostartCommand::Status { json: true },
        });
        let remove = cmd_device(DeviceCommand::Autostart {
            command: AutostartCommand::Remove { json: true },
        });
        let gone = !unit.exists();
        #[cfg(target_os = "android")]
        {
            std::env::remove_var("PREFIX");
            match old_home {
                Some(h) => std::env::set_var("HOME", h),
                None => std::env::remove_var("HOME"),
            }
        }
        #[cfg(not(target_os = "android"))]
        std::env::remove_var("XDG_CONFIG_HOME");
        assert_eq!(install, 0);
        assert!(unit_text.contains("device daemon"), "{unit_text}");
        assert_eq!(status, 0);
        assert_eq!(remove, 0);
        assert!(gone);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&cfg);
        #[cfg(target_os = "android")]
        let _ = std::fs::remove_dir_all(&home);
    }
}
