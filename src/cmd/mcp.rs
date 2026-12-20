//! `tgcli mcp`: a Model Context Protocol server on stdin and stdout.
//!
//! Tools are read from the clap model, one per leaf subcommand, so they
//! follow the CLI without being written twice. A call runs this binary as a
//! child process with the matching argv: stdout here is the JSON-RPC stream,
//! and every command prints its results to stdout, so they cannot run
//! in-process. Calls run one at a time so two children never share the
//! session database.

use crate::Cli;
use anyhow::{Context, Result};
use clap::{ArgAction, Command};
use serde_json::{json, Map, Value};
use std::any::TypeId;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Mutex};
use tokio::task::AbortHandle;

#[derive(clap::Args, Debug, Clone)]
pub struct McpArgs {}

/// Protocol versions this server speaks, newest first.
const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "Read and send Telegram only through these tools. Do not run the \
tgcli binary or read its SQLite store or data folder directly; the store can be stale and \
bypasses the server's checks. For bulk reads across chats, use messages_search with its \
from/chat/date filters, or messages_list with a higher limit, after sync or messages_fetch. \
Reads (chats_list, messages_list, messages_search) use the local database: run sync first, \
or a reader sees stale data. chat, to, user, from and ignore take a numeric ID, an @username \
or an exact chat name (from also takes \"me\"). Ask the user before anything others can see \
or that cannot be undone (sending, editing, deleting, reacting, joining, leaving, banning, \
pressing bot buttons) and show them the exact text and recipient first. If a tool says the \
session is not authenticated, log in with auth_start and auth_code, asking the user for \
each value.";

/// Commands that are not tools: long-running, interactive, local setup, or
/// wiping data. `auth` is listed by leaf so `auth status|start|code` stay.
const DENIED: &[&[&str]] = &[
    &["mcp"],
    &["daemon"],
    &["daemon-service"],
    &["completions"],
    &["skill"],
    &["version"],
    &["clear"],
    &["wipe"],
    &["auth", "password"],
    &["auth", "logout"],
    // `messages_list` reads the same messages, a page at a time.
    &["messages", "export"],
];

/// Flags whose values the child resolves from names (see `peer_args`).
const PEER_FLAGS: &[&str] = &["chat", "to", "user", "from", "ignore"];

/// Leaf names that only read.
const READ_ONLY: &[&str] = &[
    "list", "show", "search", "context", "latest", "buttons", "status", "members", "messages",
];

/// Leaf names that remove or undo something.
const DESTRUCTIVE: &[&str] = &["delete", "leave", "ban", "kick", "block", "demote"];

/// Commands whose leaf name says less than the command does.
const READ_ONLY_PATHS: &[&[&str]] = &[&["export"]];
const DESTRUCTIVE_PATHS: &[&[&str]] = &[&["drafts", "clear"], &["folders", "remove"]];

/// Global options the server sets itself.
const GLOBAL_IDS: &[&str] = &["store", "output", "json", "help", "version"];

const OUTPUT_FORMATS: &[&str] = &["markdown", "json", "text"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Bool,
    Integer,
    String,
    List,
}

#[derive(Debug, Clone)]
struct Param {
    /// Name in the tool's input schema.
    name: String,
    /// Long flag without dashes; `None` for a positional.
    flag: Option<String>,
    kind: Kind,
    required: bool,
    help: String,
    choices: Vec<String>,
}

#[derive(Debug, Clone)]
struct Tool {
    name: String,
    path: Vec<String>,
    description: String,
    params: Vec<Param>,
    read_only: bool,
    destructive: bool,
}

impl Tool {
    fn schema(&self) -> Value {
        let mut props = Map::new();
        let mut required = Vec::new();
        for p in &self.params {
            let mut prop = match p.kind {
                Kind::Bool => json!({ "type": "boolean" }),
                Kind::Integer => json!({ "type": "integer" }),
                Kind::String => json!({ "type": "string" }),
                Kind::List => json!({ "type": "array", "items": { "type": "string" } }),
            };
            if !p.help.is_empty() {
                prop["description"] = json!(p.help);
            }
            if !p.choices.is_empty() {
                prop["enum"] = json!(p.choices);
            }
            if p.required {
                required.push(p.name.clone());
            }
            props.insert(p.name.clone(), prop);
        }
        props.insert(
            "output".into(),
            json!({
                "type": "string",
                "enum": OUTPUT_FORMATS,
                "description": "Result format (default markdown)",
            }),
        );
        json!({
            "type": "object",
            "properties": props,
            "required": required,
            "additionalProperties": false,
        })
    }

    fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "title": format!("tgcli {}", self.path.join(" ")),
            "description": self.description,
            "inputSchema": self.schema(),
            "annotations": {
                "readOnlyHint": self.read_only,
                "destructiveHint": self.destructive,
                "openWorldHint": true,
            },
        })
    }

    /// The argv after the global options, or a message for the model.
    fn argv(&self, args: &Map<String, Value>) -> Result<Vec<String>, String> {
        for key in args.keys() {
            if key != "output" && !self.params.iter().any(|p| &p.name == key) {
                return Err(format!("unknown argument `{key}` for {}", self.name));
            }
        }
        let mut argv = self.path.clone();
        let mut positionals = Vec::new();
        for p in &self.params {
            let Some(value) = args.get(&p.name).filter(|v| !v.is_null()) else {
                if p.required {
                    return Err(format!("missing required argument `{}`", p.name));
                }
                continue;
            };
            let values = match (p.kind, value) {
                (Kind::Bool, Value::Bool(true)) => {
                    argv.push(format!("--{}", p.flag.as_deref().unwrap_or(&p.name)));
                    continue;
                }
                (Kind::Bool, Value::Bool(false)) => continue,
                (Kind::Bool, _) => return Err(format!("`{}` must be a boolean", p.name)),
                (Kind::List, Value::Array(items)) => items
                    .iter()
                    .map(|v| scalar(&p.name, v))
                    .collect::<Result<Vec<_>, _>>()?,
                (_, v) => vec![scalar(&p.name, v)?],
            };
            for v in values {
                match &p.flag {
                    // `--flag=value` keeps values that start with `-` intact.
                    Some(flag) => argv.push(format!("--{flag}={v}")),
                    None => positionals.push(v),
                }
            }
        }
        if !positionals.is_empty() {
            argv.push("--".into());
            argv.extend(positionals);
        }
        Ok(argv)
    }
}

fn scalar(name: &str, value: &Value) -> Result<String, String> {
    match value {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        _ => Err(format!("`{name}` must be a string or number")),
    }
}

/// One tool per leaf subcommand that is not in [`DENIED`].
fn tools(root: &Command) -> Vec<Tool> {
    let mut out = Vec::new();
    collect(root, &mut Vec::new(), &mut out);
    out
}

fn collect(cmd: &Command, path: &mut Vec<String>, out: &mut Vec<Tool>) {
    for sub in cmd.get_subcommands() {
        let name = sub.get_name();
        if name == "help" || sub.is_hide_set() {
            continue;
        }
        path.push(name.to_string());
        let denied = DENIED
            .iter()
            .any(|d| d.len() <= path.len() && d.iter().zip(path.iter()).all(|(a, b)| *a == b));
        if !denied {
            // `sync` runs on its own as well as through `sync chats|msgs`.
            // Plain `auth` prompts at a terminal, so it is not a tool.
            let standalone = !sub.has_subcommands() || !sub.is_subcommand_required_set();
            if standalone && path.as_slice() != ["auth"] {
                out.push(tool(sub, path));
            }
            collect(sub, path, out);
        }
        path.pop();
    }
}

fn tool(cmd: &Command, path: &[String]) -> Tool {
    let leaf = path.last().map(String::as_str).unwrap_or_default();
    let params = cmd
        .get_arguments()
        .filter(|a| !a.is_hide_set() && !GLOBAL_IDS.contains(&a.get_id().as_str()))
        .map(param)
        .collect();
    let description = cmd
        .get_long_about()
        .or_else(|| cmd.get_about())
        .map(|s| s.to_string())
        .unwrap_or_default();
    Tool {
        name: path.join("_").replace('-', "_"),
        path: path.to_vec(),
        description,
        params,
        read_only: READ_ONLY.contains(&leaf) || READ_ONLY_PATHS.iter().any(|p| path == *p),
        destructive: DESTRUCTIVE.contains(&leaf) || DESTRUCTIVE_PATHS.iter().any(|p| path == *p),
    }
}

fn param(arg: &clap::Arg) -> Param {
    let long = arg.get_long().map(str::to_string);
    // `chats show --id` also answers to `--chat`, which takes names.
    let peer = long
        .iter()
        .cloned()
        .chain(
            arg.get_visible_aliases()
                .into_iter()
                .flatten()
                .map(str::to_string),
        )
        .find(|f| PEER_FLAGS.contains(&f.as_str()));
    let flag = peer.clone().or(long);
    let kind = match arg.get_action() {
        ArgAction::SetTrue => Kind::Bool,
        ArgAction::Append => Kind::List,
        _ if peer.is_some() => Kind::String,
        _ if is_integer(arg) => Kind::Integer,
        _ => Kind::String,
    };
    let name = flag
        .clone()
        .unwrap_or_else(|| arg.get_id().to_string())
        .replace('-', "_");
    let choices = arg
        .get_possible_values()
        .iter()
        .filter(|v| !v.is_hide_set())
        .map(|v| v.get_name().to_string())
        .collect();
    let help = arg.get_help().map(|h| h.to_string()).unwrap_or_default();
    Param {
        name,
        flag,
        kind,
        required: arg.is_required_set(),
        help,
        choices,
    }
}

fn is_integer(arg: &clap::Arg) -> bool {
    let id = arg.get_value_parser().type_id();
    [
        TypeId::of::<i64>(),
        TypeId::of::<i32>(),
        TypeId::of::<u64>(),
        TypeId::of::<u32>(),
        TypeId::of::<usize>(),
    ]
    .iter()
    .any(|t| id == *t)
}

/// Internal env var set by `tgcli-mcp` when spawning a single-tool child process.
pub const WORKER_ENV: &str = "TGCLI_MCP_WORKER";

/// How the MCP server spawns tool child processes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecMode {
    /// Invoke `tgcli --store=... --output=... <argv>` directly.
    Cli,
    /// Invoke `tgcli-mcp` in worker mode with JSON argv on stdin.
    McpWorker,
}

/// Whether `cmd` is permitted in the standalone `tgcli-mcp` binary.
pub fn is_allowed_command(cmd: &crate::cmd::Command) -> bool {
    use crate::cmd::{auth::AuthCommand, messages::MessagesCommand, Command};
    match cmd {
        Command::Mcp(_)
        | Command::Daemon(_)
        | Command::DaemonService(_)
        | Command::Completions { .. }
        | Command::Skill { .. }
        | Command::Version
        | Command::Clear(_)
        | Command::Wipe(_) => false,
        Command::Auth(a) => matches!(
            a.cmd,
            Some(AuthCommand::Status | AuthCommand::Start { .. } | AuthCommand::Code { .. })
        ),
        Command::Messages { cmd } => !matches!(cmd, MessagesCommand::Export { .. }),
        _ => true,
    }
}

/// Runs tools as child processes of this binary, one at a time.
struct Runner {
    exe: PathBuf,
    store: String,
    mode: ExecMode,
    tools: HashMap<String, Tool>,
    lock: Mutex<()>,
}

impl Runner {
    async fn call(&self, params: &Value) -> Result<Value, RpcError> {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let tool = self
            .tools
            .get(name)
            .ok_or_else(|| RpcError::invalid_params(format!("unknown tool `{name}`")))?;
        let empty = Map::new();
        let args = match params.get("arguments") {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(m)) => m,
            Some(_) => return Err(RpcError::invalid_params("arguments must be an object")),
        };
        let output = match args.get("output") {
            None | Some(Value::Null) => "markdown",
            Some(Value::String(s)) if OUTPUT_FORMATS.contains(&s.as_str()) => s,
            Some(_) => return Ok(tool_error("`output` must be markdown, json or text")),
        };
        let argv = match tool.argv(args) {
            Ok(argv) => argv,
            Err(msg) => return Ok(tool_error(&msg)),
        };

        let _guard = self.lock.lock().await;
        let result = match self.mode {
            ExecMode::Cli => {
                tokio::process::Command::new(&self.exe)
                    .arg(format!("--store={}", self.store))
                    .arg(format!("--output={output}"))
                    .args(&argv)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true)
                    .output()
                    .await
            }
            ExecMode::McpWorker => {
                let mut full_argv = Vec::with_capacity(argv.len() + 3);
                full_argv.push("tgcli".to_string());
                full_argv.push(format!("--store={}", self.store));
                full_argv.push(format!("--output={output}"));
                full_argv.extend(argv);
                let payload = match serde_json::to_vec(&full_argv) {
                    Ok(bytes) => bytes,
                    Err(e) => return Ok(tool_error(&format!("could not encode tool args: {e}"))),
                };
                match tokio::process::Command::new(&self.exe)
                    .env(WORKER_ENV, "1")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()
                {
                    Ok(mut child) => {
                        if let Some(mut stdin) = child.stdin.take() {
                            if let Err(e) = stdin.write_all(&payload).await {
                                return Ok(tool_error(&format!("could not send tool args: {e}")));
                            }
                            let _ = stdin.shutdown().await;
                        }
                        child.wait_with_output().await
                    }
                    Err(e) => Err(e),
                }
            }
        };
        let out = match result {
            Ok(out) => out,
            Err(e) => return Ok(tool_error(&format!("could not run tgcli: {e}"))),
        };
        let stdout = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).trim_end().to_string();
        if out.status.success() {
            let mut content = Vec::new();
            if !stdout.is_empty() {
                content.push(json!({ "type": "text", "text": stdout }));
            }
            if !stderr.is_empty() {
                content.push(json!({ "type": "text", "text": stderr }));
            }
            if content.is_empty() {
                content.push(json!({ "type": "text", "text": "Done." }));
            }
            return Ok(json!({ "content": content, "isError": false }));
        }
        let mut msg = match out.status.code() {
            Some(3) => {
                format!("Not authenticated: log in with auth_start and auth_code.\n{stderr}")
            }
            _ => stderr,
        };
        if !stdout.is_empty() {
            msg = format!("{msg}\n{stdout}");
        }
        Ok(tool_error(msg.trim()))
    }
}

fn tool_error(msg: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": msg }], "isError": true })
}

struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn invalid_params(message: impl Into<String>) -> Self {
        Self {
            code: -32602,
            message: message.into(),
        }
    }
}

fn response(id: &Value, result: Result<Value, RpcError>) -> Value {
    match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(e) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": e.code, "message": e.message },
        }),
    }
}

fn initialize(params: &Value) -> Value {
    let asked = params.get("protocolVersion").and_then(Value::as_str);
    let version = asked
        .filter(|v| PROTOCOL_VERSIONS.contains(v))
        .unwrap_or(PROTOCOL_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": {
            "name": "tgcli",
            "title": "tgcli",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": INSTRUCTIONS,
    })
}

pub async fn run(cli: &Cli) -> Result<()> {
    run_server(cli.store_dir(), ExecMode::Cli).await
}

pub async fn run_server(store: String, mode: ExecMode) -> Result<()> {
    let exe = std::env::current_exe().context("cannot find the tgcli binary")?;
    let tools = tools(&crate::help::command());
    let tool_list: Vec<Value> = tools.iter().map(Tool::to_json).collect();
    let runner = Arc::new(Runner {
        exe,
        store,
        mode,
        tools: tools.into_iter().map(|t| (t.name.clone(), t)).collect(),
        lock: Mutex::new(()),
    });

    // One writer, so responses from concurrent calls never interleave.
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(msg) = rx.recv().await {
            let mut line = msg.to_string();
            line.push('\n');
            if stdout.write_all(line.as_bytes()).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });

    let calls: Arc<std::sync::Mutex<HashMap<String, AbortHandle>>> = Arc::default();
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(msg) => msg,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") },
                });
                let _ = tx.send(err);
                continue;
            }
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = msg.get("id").cloned() else {
            // A notification. Only cancellation needs an action.
            if method == "notifications/cancelled" {
                let key = params.get("requestId").map(Value::to_string);
                if let Some(handle) = key.and_then(|k| lock(&calls).remove(&k)) {
                    handle.abort();
                }
            }
            continue;
        };
        if method.is_empty() {
            // A response to a request this server never sends.
            continue;
        }
        let reply = match method {
            "initialize" => Ok(initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tool_list })),
            "tools/call" => {
                let (runner, tx, calls2) = (runner.clone(), tx.clone(), calls.clone());
                let key = id.to_string();
                // Hold the map lock until the handle is stored, so the task's
                // own removal cannot run first.
                let mut map = lock(&calls);
                let task = tokio::spawn(async move {
                    let reply = response(&id, runner.call(&params).await);
                    lock(&calls2).remove(&id.to_string());
                    let _ = tx.send(reply);
                });
                map.insert(key, task.abort_handle());
                continue;
            }
            other => Err(RpcError {
                code: -32601,
                message: format!("method not found: {other}"),
            }),
        };
        let _ = tx.send(response(&id, reply));
    }
    drop(tx);
    let _ = writer.await;
    Ok(())
}

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all() -> HashMap<String, Tool> {
        tools(&crate::help::command())
            .into_iter()
            .map(|t| (t.name.clone(), t))
            .collect()
    }

    fn args(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn denied_commands_are_not_tools() {
        let tools = all();
        for name in [
            "mcp",
            "daemon",
            "wipe",
            "clear",
            "auth_password",
            "auth_logout",
            "messages_export",
        ] {
            assert!(!tools.contains_key(name), "{name} should not be a tool");
        }
        for name in [
            "auth_status",
            "auth_start",
            "send",
            "sync",
            "sync_chats",
            "messages_list",
            "chats_invite_link",
        ] {
            assert!(tools.contains_key(name), "{name} should be a tool");
        }
    }

    #[test]
    fn names_are_unique() {
        let list = tools(&crate::help::command());
        assert_eq!(list.len(), all().len());
    }

    #[test]
    fn peer_flags_are_strings() {
        let tools = all();
        let show = &tools["chats_show"];
        let chat = show.params.iter().find(|p| p.name == "chat").unwrap();
        assert_eq!(chat.kind, Kind::String);
        assert_eq!(chat.flag.as_deref(), Some("chat"));
        let id = tools["messages_show"]
            .params
            .iter()
            .find(|p| p.name == "id");
        assert_eq!(id.map(|p| p.kind), Some(Kind::Integer));
    }

    #[test]
    fn argv_uses_inline_flags_and_trailing_positionals() {
        let tools = all();
        let argv = tools["messages_search"]
            .argv(&args(json!({
                "query": "-urgent",
                "chat": "@alice",
                "limit": 5,
                "today": true,
                "global": false,
                "ignore": ["1", 2],
            })))
            .unwrap();
        assert_eq!(
            argv,
            [
                "messages",
                "search",
                "--chat=@alice",
                "--limit=5",
                "--today",
                "--ignore=1",
                "--ignore=2",
                "--",
                "-urgent",
            ]
        );
    }

    #[test]
    fn argv_rejects_unknown_and_missing() {
        let tools = all();
        let send = &tools["messages_show"];
        assert!(send.argv(&args(json!({ "chat": "x" }))).is_err());
        assert!(send
            .argv(&args(json!({ "chat": "x", "id": 1, "bogus": 1 })))
            .is_err());
    }

    #[test]
    fn annotations() {
        let tools = all();
        assert!(tools["messages_list"].read_only);
        assert!(!tools["send"].read_only);
        assert!(tools["messages_delete"].destructive);
        assert!(!tools["send"].destructive);
        assert!(tools["export"].read_only);
        assert!(tools["drafts_clear"].destructive);
        assert!(tools["folders_remove"].destructive);
    }

    #[test]
    fn initialize_negotiates_version() {
        let known = initialize(&json!({ "protocolVersion": "2025-03-26" }));
        assert_eq!(known["protocolVersion"], "2025-03-26");
        let unknown = initialize(&json!({ "protocolVersion": "1999-01-01" }));
        assert_eq!(unknown["protocolVersion"], PROTOCOL_VERSIONS[0]);
    }

    #[test]
    fn initialize_includes_instructions() {
        let res = initialize(&json!({ "protocolVersion": PROTOCOL_VERSIONS[0] }));
        let instructions = res["instructions"]
            .as_str()
            .expect("initialize result should include instructions");
        assert!(instructions.contains("Read and send Telegram only through these tools."));
        assert!(instructions.contains(
            "Do not run the tgcli binary or read its SQLite store or data folder directly"
        ));
        assert!(instructions.contains("messages_search"));
        assert!(instructions.contains("messages_list"));
        assert!(instructions.contains("sync"));
        assert!(instructions.contains("messages_fetch"));
    }

    #[test]
    fn bulk_read_tool_descriptions_and_from_me_without_query() {
        let tools = all();
        let search = &tools["messages_search"];
        let list = &tools["messages_list"];
        assert!(
            search.description.contains("bulk reads"),
            "messages_search description missing bulk reads note: {}",
            search.description
        );
        assert!(
            list.description.contains("bulk reads"),
            "messages_list description missing bulk reads note: {}",
            list.description
        );

        let schema = search.schema();
        let required = schema["required"].as_array().unwrap();
        assert!(
            !required.iter().any(|v| v == "query"),
            "messages_search query should be optional"
        );
        let argv = search.argv(&args(json!({ "from": "me" }))).unwrap();
        assert_eq!(argv, ["messages", "search", "--from=me"]);
    }
}
