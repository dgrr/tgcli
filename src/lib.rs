mod app;
mod cloud;
mod cmd;
mod error;
mod help;
mod human_peer;
mod out;
mod peer_args;
mod shutdown;
mod store;
mod tg;

use clap::{FromArgMatches, Parser};
use std::ffi::OsString;

#[derive(Parser, Debug, Clone)]
#[command(
    name = "tgcli",
    version,
    about = "Telegram CLI (pure Rust, no TDLib)",
    after_help = "Notes\n  \
                  --chat, --to, --user, --from and --ignore take an ID, @username or chat name.\n  \
                  TGCLI_STORE and TGCLI_OUTPUT set the defaults for --store and --output.\n  \
                  Agents: `tgcli skill show` prints a guide, `tgcli skill install` installs it."
)]
pub struct Cli {
    /// Store directory
    #[arg(long, global = true, env = "TGCLI_STORE", default_value = DEFAULT_STORE, hide_env = true)]
    pub store: String,

    /// text, json, markdown or none
    #[arg(
        long,
        global = true,
        value_enum,
        env = "TGCLI_OUTPUT",
        default_value = "text",
        hide_possible_values = true,
        hide_env = true
    )]
    pub output: out::OutputMode,

    /// Shorthand for --output json
    #[arg(long, global = true, conflicts_with = "output")]
    pub json: bool,

    #[command(subcommand)]
    pub command: cmd::Command,
}

pub const DEFAULT_STORE: &str = "~/.tgcli";

impl Cli {
    pub fn store_dir(&self) -> String {
        expand_home(&self.store)
    }
}

/// Expand a leading `~/` to the home directory.
pub fn expand_home(path: &str) -> String {
    match (path.strip_prefix("~/"), dirs::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest).to_string_lossy().into_owned(),
        _ => path.to_string(),
    }
}

/// Exit code for an error: 3 when the session is not authenticated, else 1.
fn exit_code(err: &anyhow::Error) -> i32 {
    if err.downcast_ref::<app::NotAuthenticated>().is_some() {
        3
    } else {
        1
    }
}

fn stdout_is_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal()
}

/// Whether errors should be JSON, decided before argv is parsed.
fn wants_json(args: &[OsString]) -> bool {
    let env_json = std::env::var("TGCLI_OUTPUT").is_ok_and(|v| v == "json");
    env_json
        || args
            .windows(2)
            .any(|w| w[0] == "--output" && w[1] == "json")
        || args.iter().any(|a| a == "--json" || a == "--output=json")
}

fn report_error(err: &anyhow::Error, json: bool) -> ! {
    let code = exit_code(err);
    if json {
        let body = serde_json::json!({ "error": format!("{err:#}"), "exit_code": code });
        eprintln!("{body}");
    } else {
        eprintln!("Error: {err:#}");
    }
    std::process::exit(code);
}

/// Run the full CLI binary (`tgcli`).
pub async fn run_cli(args: Vec<OsString>) {
    run_args(args, false).await;
}

/// True when `tgcli-mcp` was spawned by itself to execute a single MCP tool call.
pub fn is_mcp_worker() -> bool {
    std::env::var_os(cmd::mcp::WORKER_ENV).is_some() && std::env::args_os().len() == 1
}

/// Run the standalone MCP server (`tgcli-mcp`).
pub async fn run_mcp_server(store: String, human: bool) -> anyhow::Result<()> {
    cmd::mcp::run_server(store, cmd::mcp::ExecMode::McpWorker, human).await
}

/// Execute a single MCP tool call inside a `tgcli-mcp` worker child process.
pub async fn run_mcp_worker() {
    use std::io::Read;

    let mut buf = Vec::new();
    if let Err(e) = std::io::stdin().read_to_end(&mut buf) {
        report_error(&anyhow::anyhow!("failed to read worker args: {e}"), false);
    }
    let raw_args: Vec<String> = match serde_json::from_slice(&buf) {
        Ok(args) => args,
        Err(e) => report_error(&anyhow::anyhow!("invalid worker args: {e}"), false),
    };
    let args: Vec<OsString> = raw_args.into_iter().map(OsString::from).collect();
    run_args(args, true).await;
}

async fn run_args(args: Vec<OsString>, mcp_only: bool) {
    let json_errors = wants_json(&args);
    let args = match peer_args::resolve(args).await {
        Ok(args) => args,
        Err(e) => report_error(&e, json_errors),
    };
    let matches = help::command().get_matches_from(args);
    let mut cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    if cli.json {
        cli.output = out::OutputMode::Json;
    }
    if mcp_only && !cmd::mcp::is_allowed_command(&cli.command) {
        report_error(
            &anyhow::anyhow!("command is not allowed in tgcli-mcp"),
            cli.output.is_json(),
        );
    }
    // JSON is pretty at a terminal, one line per document in pipes.
    out::set_pretty_json(stdout_is_terminal());

    // Set up global shutdown handler
    let shutdown = shutdown::ShutdownController::new();
    shutdown::set_global(shutdown.clone());

    // Spawn signal handler task
    let shutdown_clone = shutdown.clone();
    tokio::spawn(async move {
        if let Ok(()) = tokio::signal::ctrl_c().await {
            log::info!("Received Ctrl+C, initiating graceful shutdown...");
            shutdown_clone.trigger();
        }
    });

    let json_output = cli.output.is_json();
    if let Ok(raw_checks) = std::env::var(human_peer::VERIFY_PEERS_ENV) {
        if let Err(e) = human_peer::verify_cli_peers(&cli, &raw_checks).await {
            if shutdown.is_triggered() {
                std::process::exit(0);
            }
            report_error(&e, json_output);
        }
    }
    if let Err(e) = cmd::run(cli).await {
        // Don't report error if we're shutting down gracefully
        if shutdown.is_triggered() {
            std::process::exit(0);
        }
        report_error(&e, json_output);
    }
}
