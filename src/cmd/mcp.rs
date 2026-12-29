//! `tgcli mcp`: a Model Context Protocol server on stdin and stdout.
//!
//! Tools are read from the clap model, one per leaf subcommand, so they
//! follow the CLI without being written twice. A call runs this binary as a
//! child process with the matching argv: stdout here is the JSON-RPC stream,
//! and every command prints its results to stdout, so they cannot run
//! in-process. Calls run one at a time so two children never share the
//! session database.

use crate::human_peer::{parse_human_peer_arg, PeerCheck, VERIFY_PEERS_ENV};
use crate::peer_args::LIVE_NAMES_ENV;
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

#[derive(clap::Args, Debug, Clone, Default)]
pub struct McpArgs {
    /// Require "<name> (<id>)" targets on write tools and verify them against Telegram
    #[arg(long)]
    pub human: bool,
}

/// Protocol versions this server speaks, newest first.
const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const READ_INSTRUCTIONS: &str = "Read and send Telegram only through these tools. Do not run the \
tgcli binary or read its SQLite store or data folder directly; the store can be stale and \
bypasses the server's checks. Reads query Telegram live by default and need no sync: just call \
chats_list, messages_list, messages_search, messages_show, messages_context, topics_list, \
topics_messages, contacts_list or export. Results are also cached in this account's local \
database. Pass source: \"local\" to read only that database, for offline use or full-text \
search syntax; it holds what was synced or read before, so it can be stale or have gaps. A \
failed live read is an error, never a silent local result: tell the user before you retry with \
source: \"local\". When a result says it is incomplete, narrow it with chat, after or before, or \
tell the user what is missing. sync and messages_fetch are optional; use them only to index \
history for local reads. For bulk reads across chats, use messages_search with its \
from/chat/date filters, or messages_list with a higher limit; adding a text query or a chat \
makes them much faster. ";

const TARGET_INSTRUCTIONS: &str = "chat, to, user, from and ignore take a numeric ID, an \
@username or an exact chat name (from also takes \"me\"). Live reads look names up on Telegram; \
tools that change something look them up in the local database, so use the numeric ID or read \
the chat first. ";

const HUMAN_TARGET_INSTRUCTIONS: &str = "Read tools (chats_list, chats_show, chats_search, \
contacts_list, users_show) return each peer's numeric id and exact name (pass output: \"json\" \
for structured JSON). On read tools, chat, user, from and ignore take a numeric ID, an \
@username or an exact chat name (from also takes \"me\"). On acting/write tools (send, \
messages_edit, messages_delete, messages_forward, messages_pin, chats_ban, etc.), peer targets \
(chat, to, user, chat_id, include) must be formatted as \"<name> (<id>)\" (for example \
\"Alice Example (100200300)\" or \"Core Team (400500600)\") so approval cards show who is \
affected; the server resolves <id> on Telegram and rejects mismatches. ";

const SAFETY_INSTRUCTIONS: &str = "Ask the user before anything others can see or that cannot be \
undone (sending, editing, deleting, reacting, joining, leaving, banning, pressing bot buttons) \
and show them the exact text and recipient first. If a tool says the session is not \
authenticated, log in with auth_start and auth_code, asking the user for each value.";

/// Replaces the CLI help of `--source`, whose default is the other way round.
const SOURCE_HELP: &str = "cloud (default): query Telegram live, no sync needed. local: read only \
the local database, which works offline but can be stale or have gaps";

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

/// Options that write a file, kept out of a tool that is marked read-only.
const EXPORT_FILE_IDS: &[&str] = &["file", "format"];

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
    /// True in `--human` mode when values must be `"<name> (<id>)"` and verified on Telegram.
    human_peer: bool,
}

/// The option that picks between Telegram and the local database.
const SOURCE: &str = "source";
const CLOUD: &str = "cloud";
const LOCAL: &str = "local";

impl Param {
    fn is_source(&self) -> bool {
        self.name == SOURCE
    }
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
            if p.is_source() {
                prop["default"] = json!(CLOUD);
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

    /// The argv after the global options, plus any `--human` peer checks, or a message for the model.
    fn prepare(&self, args: &Map<String, Value>) -> Result<(Vec<String>, Vec<PeerCheck>), String> {
        for key in args.keys() {
            if key != "output" && !self.params.iter().any(|p| &p.name == key) {
                return Err(format!("unknown argument `{key}` for {}", self.name));
            }
        }
        let mut argv = self.path.clone();
        let mut positionals = Vec::new();
        let mut checks = Vec::new();
        for p in &self.params {
            let Some(value) = args.get(&p.name).filter(|v| !v.is_null()) else {
                if p.required {
                    return Err(format!("missing required argument `{}`", p.name));
                }
                if p.is_source() {
                    argv.push(format!("--{SOURCE}={CLOUD}"));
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
                (Kind::List, _) => return Err(format!("`{}` must be an array", p.name)),
                (_, v) => vec![scalar(&p.name, v)?],
            };
            for v in values {
                let resolved = if p.human_peer {
                    let (bare_id, check) =
                        parse_human_peer_arg(&p.name, &v).map_err(|e| e.to_string())?;
                    checks.push(check);
                    bare_id.to_string()
                } else {
                    v
                };
                match &p.flag {
                    // `--flag=value` keeps values that start with `-` intact.
                    Some(flag) => argv.push(format!("--{flag}={resolved}")),
                    None => positionals.push(resolved),
                }
            }
        }
        if !positionals.is_empty() {
            argv.push("--".into());
            argv.extend(positionals);
        }
        Ok((argv, checks))
    }

    /// Where this call reads from: `None` for tools without a choice.
    fn source<'a>(&self, args: &'a Map<String, Value>) -> Option<&'a str> {
        self.params.iter().find(|p| p.is_source())?;
        Some(args.get(SOURCE).and_then(Value::as_str).unwrap_or(CLOUD))
    }

    /// Whether peer names in this call are looked up on Telegram.
    fn uses_live_names(&self, args: &Map<String, Value>) -> bool {
        !is_acting_tool(&self.path, self.read_only) && self.source(args) != Some(LOCAL)
    }

    #[cfg(test)]
    fn argv(&self, args: &Map<String, Value>) -> Result<Vec<String>, String> {
        self.prepare(args).map(|(argv, _)| argv)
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
fn tools(root: &Command, human: bool) -> Vec<Tool> {
    let mut out = Vec::new();
    collect(root, &mut Vec::new(), human, &mut out);
    out
}

fn collect(cmd: &Command, path: &mut Vec<String>, human: bool, out: &mut Vec<Tool>) {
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
                out.push(tool(sub, path, human));
            }
            collect(sub, path, human, out);
        }
        path.pop();
    }
}

fn is_acting_tool(path: &[String], read_only: bool) -> bool {
    if read_only {
        return false;
    }
    let segs: Vec<&str> = path.iter().map(String::as_str).collect();
    !matches!(
        segs.as_slice(),
        ["sync", ..] | ["messages", "fetch"] | ["messages", "download"]
    )
}

fn is_extra_peer_arg(path: &[String], arg_id: &str) -> bool {
    let segs: Vec<&str> = path.iter().map(String::as_str).collect();
    matches!(
        (segs.as_slice(), arg_id),
        (["chats", "delete"], "chat_id") | (["folders", "create"], "include")
    )
}

fn human_param_help(name: &str, kind: Kind, base_help: &str) -> String {
    let mut stem = base_help.trim();
    for suffix in [
        "; also takes @username or exact name",
        ", @username or exact name",
        " (as --chat it also takes an @username or exact name)",
        " (as --user it also takes an @username or exact name)",
    ] {
        if let Some(stripped) = stem.strip_suffix(suffix) {
            stem = stripped;
            break;
        }
    }
    let stem = stem.trim_end_matches('.');
    match (kind, name) {
        (Kind::List, _) => format!(
            "{stem}. Each item must be \"<name> (<id>)\" \
             (for example \"Core Team (400500600)\"), verified against Telegram before running."
        ),
        (_, "user") => format!(
            "{stem} in \"<name> (<id>)\" format \
             (for example \"Alice Example (100200300)\" or \"@alice (100200300)\"), \
             verified against Telegram before running."
        ),
        _ => format!(
            "{stem} in \"<name> (<id>)\" format \
             (for example \"Core Team (400500600)\" or \"Alice Example (100200300)\"), \
             verified against Telegram before running."
        ),
    }
}

fn format_param_list(names: &[&str]) -> String {
    let quoted: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
    match quoted.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [first, second] => format!("{first} and {second}"),
        many => {
            let (last, head) = many.split_last().unwrap_or((&quoted[0], &[]));
            format!("{}, and {last}", head.join(", "))
        }
    }
}

fn human_tool_description(base: &str, peer_params: &[&str]) -> String {
    if peer_params.is_empty() {
        return base.to_string();
    }
    let params = format_param_list(peer_params);
    let note = format!(
        "Human verification: pass {params} as \"<name> (<id>)\" where <name> matches \
         the Telegram chat title (or @username / \"title (@username)\") for groups and \
         channels, or the user's full name (or @username / \"Full Name (@username)\") \
         for private chats. The numeric <id> is authoritative and verified before running."
    );
    if base.is_empty() {
        note
    } else if base.ends_with('.') {
        format!("{base} {note}")
    } else {
        format!("{base}. {note}")
    }
}

fn tool(cmd: &Command, path: &[String], human: bool) -> Tool {
    let leaf = path.last().map(String::as_str).unwrap_or_default();
    let read_only = READ_ONLY.contains(&leaf) || READ_ONLY_PATHS.iter().any(|p| path == *p);
    let destructive = DESTRUCTIVE.contains(&leaf) || DESTRUCTIVE_PATHS.iter().any(|p| path == *p);
    let enforce_human_peers = human && is_acting_tool(path, read_only);
    let params: Vec<Param> = cmd
        .get_arguments()
        .filter(|a| !a.is_hide_set() && !GLOBAL_IDS.contains(&a.get_id().as_str()))
        .filter(|a| path != ["export"] || !EXPORT_FILE_IDS.contains(&a.get_id().as_str()))
        .map(|a| param(a, path, enforce_human_peers))
        .collect();
    let base_description = cmd
        .get_long_about()
        .or_else(|| cmd.get_about())
        .map(|s| s.to_string())
        .unwrap_or_default();
    let human_names: Vec<&str> = params
        .iter()
        .filter(|p| p.human_peer)
        .map(|p| p.name.as_str())
        .collect();
    let description = human_tool_description(&base_description, &human_names);
    Tool {
        name: path.join("_").replace('-', "_"),
        path: path.to_vec(),
        description,
        params,
        read_only,
        destructive,
    }
}

fn param(arg: &clap::Arg, path: &[String], enforce_human_peers: bool) -> Param {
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
    let human_peer =
        enforce_human_peers && (peer.is_some() || is_extra_peer_arg(path, arg.get_id().as_str()));
    let kind = match arg.get_action() {
        ArgAction::SetTrue => Kind::Bool,
        ArgAction::Append => Kind::List,
        _ if peer.is_some() || human_peer => Kind::String,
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
    let base_help = arg.get_help().map(|h| h.to_string()).unwrap_or_default();
    let help = if name == SOURCE {
        SOURCE_HELP.to_string()
    } else if human_peer {
        human_param_help(&name, kind, &base_help)
    } else {
        base_help
    };
    Param {
        name,
        flag,
        kind,
        required: arg.is_required_set(),
        help,
        choices,
        human_peer,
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
        let (argv, checks) = match tool.prepare(args) {
            Ok(prepared) => prepared,
            Err(msg) => return Ok(tool_error(&msg)),
        };
        let checks_payload = if checks.is_empty() {
            None
        } else {
            match serde_json::to_string(&checks) {
                Ok(s) => Some(s),
                Err(e) => return Ok(tool_error(&format!("could not encode peer checks: {e}"))),
            }
        };

        let live_names = tool.uses_live_names(args);

        let _guard = self.lock.lock().await;
        let result = match self.mode {
            ExecMode::Cli => {
                let mut cmd = tokio::process::Command::new(&self.exe);
                cmd.env_remove(VERIFY_PEERS_ENV).env_remove(LIVE_NAMES_ENV);
                if live_names {
                    cmd.env(LIVE_NAMES_ENV, "1");
                }
                if let Some(ref payload) = checks_payload {
                    cmd.env(VERIFY_PEERS_ENV, payload);
                }
                cmd.arg(format!("--store={}", self.store))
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
                let mut cmd = tokio::process::Command::new(&self.exe);
                cmd.env(WORKER_ENV, "1")
                    .env_remove(VERIFY_PEERS_ENV)
                    .env_remove(LIVE_NAMES_ENV);
                if live_names {
                    cmd.env(LIVE_NAMES_ENV, "1");
                }
                if let Some(ref checks_json) = checks_payload {
                    cmd.env(VERIFY_PEERS_ENV, checks_json);
                }
                match cmd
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
            let source_note = match tool.source(args) {
                Some(LOCAL) => Some(
                    "Source: local database. It can be stale or have gaps; \
                     omit `source` to read Telegram.",
                ),
                Some(_) => Some("Source: Telegram, live."),
                None => None,
            };
            if let Some(note) = source_note {
                content.push(json!({ "type": "text", "text": note }));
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

fn initialize(params: &Value, human: bool) -> Value {
    let asked = params.get("protocolVersion").and_then(Value::as_str);
    let version = asked
        .filter(|v| PROTOCOL_VERSIONS.contains(v))
        .unwrap_or(PROTOCOL_VERSIONS[0]);
    let targets = if human {
        HUMAN_TARGET_INSTRUCTIONS
    } else {
        TARGET_INSTRUCTIONS
    };
    let instructions = format!("{READ_INSTRUCTIONS}{targets}{SAFETY_INSTRUCTIONS}");
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": {
            "name": "tgcli",
            "title": "tgcli",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": instructions,
    })
}

pub async fn run(cli: &Cli, args: &McpArgs) -> Result<()> {
    run_server(cli.store_dir(), ExecMode::Cli, args.human).await
}

pub async fn run_server(store: String, mode: ExecMode, human: bool) -> Result<()> {
    let exe = std::env::current_exe().context("cannot find the tgcli binary")?;
    let tools = tools(&crate::help::command(), human);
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
            "initialize" => Ok(initialize(&params, human)),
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
        tools(&crate::help::command(), false)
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
        let list = tools(&crate::help::command(), false);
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
                "--source=cloud",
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
        for writes_file in ["file", "format"] {
            assert!(!tools["export"].params.iter().any(|p| p.name == writes_file));
        }
        assert!(tools["drafts_clear"].destructive);
        assert!(tools["folders_remove"].destructive);
    }

    #[test]
    fn initialize_negotiates_version() {
        let known = initialize(&json!({ "protocolVersion": "2025-03-26" }), false);
        assert_eq!(known["protocolVersion"], "2025-03-26");
        let unknown = initialize(&json!({ "protocolVersion": "1999-01-01" }), false);
        assert_eq!(unknown["protocolVersion"], PROTOCOL_VERSIONS[0]);
    }

    #[test]
    fn initialize_includes_instructions() {
        let res = initialize(&json!({ "protocolVersion": PROTOCOL_VERSIONS[0] }), false);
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
        assert_eq!(argv, ["messages", "search", "--from=me", "--source=cloud"]);
    }

    #[test]
    fn local_reads_default_to_cloud_and_write_tools_do_not_change() {
        let tools = all();
        let mut with_source: Vec<&str> = tools
            .values()
            .filter(|t| t.params.iter().any(Param::is_source))
            .map(|t| t.name.as_str())
            .collect();
        with_source.sort_unstable();
        assert_eq!(
            with_source,
            [
                "chats_list",
                "chats_show",
                "contacts_list",
                "contacts_search",
                "contacts_show",
                "export",
                "messages_context",
                "messages_list",
                "messages_search",
                "messages_show",
                "topics_list",
                "topics_messages",
            ]
        );

        let list = &tools["messages_list"];
        let source = &list.schema()["properties"]["source"];
        assert_eq!(source["default"], "cloud");
        assert!(source["description"]
            .as_str()
            .unwrap()
            .starts_with("cloud (default)"));
        for (given, flag, live) in [
            (json!({}), "--source=cloud", true),
            (json!({ "source": null }), "--source=cloud", true),
            (json!({ "source": "cloud" }), "--source=cloud", true),
            (json!({ "source": "local" }), "--source=local", false),
        ] {
            let given = args(given);
            assert_eq!(list.argv(&given).unwrap(), ["messages", "list", flag]);
            assert_eq!(list.uses_live_names(&given), live);
        }

        // Always-live reads look names up on Telegram too; writes never do.
        assert!(tools["messages_latest"].uses_live_names(&Map::new()));
        for t in tools
            .values()
            .filter(|t| is_acting_tool(&t.path, t.read_only))
        {
            assert!(!t.uses_live_names(&Map::new()), "{}", t.name);
            assert!(t.source(&Map::new()).is_none(), "{}", t.name);
        }
    }

    fn all_human() -> HashMap<String, Tool> {
        tools(&crate::help::command(), true)
            .into_iter()
            .map(|t| (t.name.clone(), t))
            .collect()
    }

    #[test]
    fn human_mode_enforces_named_ids_on_every_acting_peer_tool() {
        let normal = all();
        let human = all_human();

        assert!(normal
            .values()
            .flat_map(|t| &t.params)
            .all(|p| !p.human_peer));
        assert_eq!(
            normal["chats_delete"]
                .params
                .iter()
                .find(|p| p.name == "chat_id")
                .map(|p| p.kind),
            Some(Kind::Integer)
        );

        for (tool_name, expected_params) in [
            ("send", &["to"][..]),
            ("messages_edit", &["chat"][..]),
            ("messages_delete", &["chat"][..]),
            ("messages_forward", &["chat", "to"][..]),
            ("messages_pin", &["chat"][..]),
            ("messages_unpin", &["chat"][..]),
            ("messages_react", &["chat"][..]),
            ("messages_click", &["chat"][..]),
            ("polls_create", &["chat"][..]),
            ("polls_vote", &["chat"][..]),
            ("read", &["chat"][..]),
            ("typing", &["chat"][..]),
            ("drafts_clear", &["chat"][..]),
            ("chats_delete", &["chat_id"][..]),
            ("chats_archive", &["chat"][..]),
            ("chats_unarchive", &["chat"][..]),
            ("chats_pin", &["chat"][..]),
            ("chats_unpin", &["chat"][..]),
            ("chats_leave", &["chat"][..]),
            ("chats_invite_link", &["chat"][..]),
            ("chats_mute", &["chat"][..]),
            ("chats_unmute", &["chat"][..]),
            ("chats_ban", &["chat", "user"][..]),
            ("chats_add", &["chat", "user"][..]),
            ("chats_kick", &["chat", "user"][..]),
            ("chats_unban", &["chat", "user"][..]),
            ("chats_promote", &["chat", "user"][..]),
            ("chats_demote", &["chat", "user"][..]),
            ("folders_create", &["include"][..]),
            ("folders_add", &["chat"][..]),
            ("folders_remove", &["chat"][..]),
            ("users_block", &["user"][..]),
            ("users_unblock", &["user"][..]),
        ] {
            let tool = &human[tool_name];
            let got: Vec<&str> = tool
                .params
                .iter()
                .filter(|p| p.human_peer)
                .map(|p| p.name.as_str())
                .collect();
            assert_eq!(
                got, expected_params,
                "unexpected human params on {tool_name}"
            );
            assert!(
                tool.description.contains("\"<name> (<id>)\""),
                "{tool_name} description missing human-mode note: {}",
                tool.description
            );
            for param_name in expected_params {
                let p = tool.params.iter().find(|p| p.name == *param_name).unwrap();
                assert!(
                    matches!(p.kind, Kind::String | Kind::List),
                    "{tool_name}.{param_name} must accept strings in --human mode"
                );
                assert!(
                    p.help.contains("\"<name> (<id>)\""),
                    "{tool_name}.{param_name} help missing format note: {}",
                    p.help
                );
                assert!(
                    !p.help.contains("also takes @username or exact name"),
                    "{tool_name}.{param_name} help still advertises bare names: {}",
                    p.help
                );
            }
        }

        for read_or_sync in [
            "chats_list",
            "chats_show",
            "chats_members",
            "messages_list",
            "messages_search",
            "messages_show",
            "messages_context",
            "messages_latest",
            "messages_buttons",
            "messages_fetch",
            "messages_download",
            "sync",
            "sync_chats",
            "sync_msgs",
            "contacts_show",
            "users_show",
            "topics_list",
            "export",
        ] {
            let tool = &human[read_or_sync];
            assert!(
                tool.params.iter().all(|p| !p.human_peer),
                "{read_or_sync} should not enforce human write checks"
            );
        }

        let init = initialize(&json!({ "protocolVersion": PROTOCOL_VERSIONS[0] }), true);
        let instructions = init["instructions"].as_str().unwrap();
        assert!(instructions.contains("\"<name> (<id>)\""));
    }

    #[test]
    fn human_mode_prepare_extracts_ids_and_checks_and_rejects_bare_names() {
        let human = all_human();

        let (argv, checks) = human["messages_forward"]
            .prepare(&args(json!({
                "chat": "Ops (Prod) (400500600)",
                "id": 77,
                "to": "Alice Example (@alice_ex) (100200300)",
            })))
            .unwrap();
        assert_eq!(
            argv,
            [
                "messages",
                "forward",
                "--chat=400500600",
                "--id=77",
                "--to=100200300",
            ]
        );
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].param, "chat");
        assert_eq!(checks[0].id, 400500600);
        assert_eq!(checks[0].provided_name.as_deref(), Some("Ops (Prod)"));
        assert_eq!(checks[1].param, "to");
        assert_eq!(checks[1].id, 100200300);
        assert_eq!(
            checks[1].provided_name.as_deref(),
            Some("Alice Example (@alice_ex)")
        );

        let (archive_argv, archive_checks) = human["chats_archive"]
            .prepare(&args(json!({
                "chat": ["Team A (10)", "Team B (20)"],
            })))
            .unwrap();
        assert_eq!(archive_argv, ["chats", "archive", "--chat=10", "--chat=20"]);
        assert_eq!(archive_checks.len(), 2);

        let err = human["send"]
            .prepare(&args(json!({
                "to": "@alice_ex",
                "message": "hello",
            })))
            .unwrap_err();
        assert!(err.contains("\"<name> (<id>)\""), "{err}");
    }
}
