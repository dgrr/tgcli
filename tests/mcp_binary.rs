use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Stdio};

fn tgcli_mcp() -> &'static str {
    env!("CARGO_BIN_EXE_tgcli-mcp")
}

#[test]
fn rejects_cli_subcommands() {
    for args in [
        &["send", "--to", "1", "--message", "hi"][..],
        &["messages", "list"][..],
        &["wipe", "--yes"][..],
    ] {
        let out = Command::new(tgcli_mcp())
            .args(args)
            .output()
            .expect("run tgcli-mcp");
        assert!(
            !out.status.success(),
            "tgcli-mcp should reject CLI subcommand {args:?}"
        );
    }
}

#[test]
fn worker_rejects_denied_command() {
    let mut child = Command::new(tgcli_mcp())
        .env("TGCLI_MCP_WORKER", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn worker");
    let payload = json!(["tgcli", "wipe", "--yes"]).to_string();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let out = child.wait_with_output().expect("wait worker");
    assert!(!out.status.success(), "worker must reject denied command");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not allowed in tgcli-mcp"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn stdio_initialize_tools_list_and_messages_search_from_me() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = dir.path().to_string_lossy().to_string();

    let mut child = Command::new(tgcli_mcp())
        .arg(format!("--store={store}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tgcli-mcp");

    let requests = [
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-11-25" }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "messages_search",
                "arguments": { "from": "me", "output": "json" }
            }
        }),
    ];
    {
        let mut stdin = child.stdin.take().unwrap();
        for req in &requests {
            writeln!(stdin, "{req}").unwrap();
        }
    }

    let out = child.wait_with_output().expect("wait tgcli-mcp");
    assert!(
        out.status.success(),
        "tgcli-mcp failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let replies: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid json-rpc response"))
        .collect();
    assert_eq!(replies.len(), 3, "expected 3 replies, got: {stdout}");

    let init = &replies[0]["result"];
    let instructions = init["instructions"].as_str().expect("instructions string");
    assert!(instructions.contains("Read and send Telegram only through these tools."));

    let tools = replies[1]["result"]["tools"]
        .as_array()
        .expect("tools array");
    let has_tool = |name: &str| tools.iter().any(|t| t["name"] == name);
    assert!(has_tool("messages_search"));
    assert!(has_tool("messages_list"));
    assert!(!has_tool("wipe"));
    assert!(!has_tool("clear"));
    assert!(!has_tool("auth_logout"));

    let call = &replies[2]["result"];
    assert_eq!(call["isError"], false, "messages_search failed: {call}");
    let text = call["content"][0]["text"].as_str().unwrap_or("");
    let body: Value = serde_json::from_str(text).expect("json tool output");
    assert_eq!(body["messages"], json!([]));
}
