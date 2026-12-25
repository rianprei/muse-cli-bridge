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
#[cfg(test)]
use bridge_core::models::{Chunk, ChunkKind};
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
    /// Interactive muse.ai TUI (muse-cli by default)
    Chat(ChatArgs),
    /// Interactive muse.ai TUI (muse-cli by default)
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
    /// Write ~/.config/systemd/user/muse-cli-bridge.service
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

/// `exec --json` view of a chunk; error payloads are engine-supplied and
/// reduced to a fixed marker so a cookie/token can never ride along.
#[cfg(test)]
fn chunk_frame(chunk: &Chunk) -> Value {
    if chunk.kind == ChunkKind::Error {
        return json!({"kind": "error", "text": "engine error", "data": {}});
    }
    json!({"kind": chunk.kind.as_str(), "text": chunk.text, "data": chunk.data})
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

fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| {
            candidate.is_file() && {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    candidate
                        .metadata()
                        .map(|m| m.permissions().mode() & 0o111 != 0)
                        .unwrap_or(false)
                }
                #[cfg(not(unix))]
                {
                    true
                }
            }
        })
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
        return match runtime().block_on(bridge_server::serve_mcp_stdio(&server)) {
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
    let state = bridge_server::ServerState::from_env(wiring::chat_engine());
    match runtime().block_on(bridge_server::serve_http(addr, state)) {
        Ok(()) => 0,
        Err(_) => {
            eprintln!("error: engine unavailable");
            1
        }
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
    if (name == "noise" || name == "muse") && which("muse-cli").is_some() {
        let mut argv = vec!["tui".to_string()];
        argv.extend(args.passthrough);
        return exec_program("muse-cli", &argv);
    }
    if EngineKind::parse(name).is_none() && name != "muse" {
        eprintln!("error: engine unavailable");
        return 1;
    }
    wiring::run_repl(if name == "muse" { "noise" } else { name })
}

fn cmd_trace(args: TraceArgs) -> i32 {
    let result = match args.value.as_deref() {
        None | Some("status") => json!({"enabled": bridge_core::trace_enabled()}),
        Some(value) => {
            let enabled = matches!(value, "on" | "true" | "1" | "yes");
            match bridge_core::set_trace_enabled(enabled) {
                Ok(result) => result,
                Err(_) => {
                    eprintln!("error: trace_config_write_failed");
                    return 1;
                }
            }
        }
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
    match command {
        HookCommand::List { json } => {
            let hooks = wiring::hooks();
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
    let store = wiring::automation_store();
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
                let mut quiet = Termios {
                    c_iflag: original.c_iflag,
                    c_oflag: original.c_oflag,
                    c_cflag: original.c_cflag,
                    c_lflag: original.c_lflag & !0o10, // ECHO
                    c_line: original.c_line,
                    c_cc: original.c_cc,
                    c_ispeed: original.c_ispeed,
                    c_ospeed: original.c_ospeed,
                };
                tcsetattr(0, 0, &mut quiet);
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
                            &[
                                "systemctl --user daemon-reload",
                                "systemctl --user enable --now muse-cli-bridge.service",
                            ],
                        )
                    }
                    AutostartCommand::Status { json } => (Ok(host::autostart_status()), json, &[]),
                    AutostartCommand::Remove { json } => (
                        host::autostart_remove(),
                        json,
                        &[
                            "systemctl --user disable --now muse-cli-bridge.service",
                            "systemctl --user daemon-reload",
                        ],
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
        Command::Device { command } => cmd_device(command),
    }
}

fn main() {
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
        let mut chunk = Chunk::new(ChunkKind::Error);
        chunk.text = "cookie=hatch_sess=x".into();
        chunk.data = json!({"token": "x"});
        let frame = chunk_frame(&chunk);
        assert_eq!(
            frame,
            json!({"kind": "error", "text": "engine error", "data": {}})
        );
        let ok = chunk_frame(&Chunk::final_text("oi"));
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
}
