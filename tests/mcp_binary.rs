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
                "arguments": { "from": "me", "output": "json", "source": "local" }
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

fn run_mcp_session(extra_args: &[&str], store: &str, requests: &[Value]) -> Vec<Value> {
    use std::io::{BufRead, BufReader};

    let mut child = Command::new(tgcli_mcp())
        .arg(format!("--store={store}"))
        .args(extra_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tgcli-mcp");

    let mut replies = Vec::with_capacity(requests.len());
    {
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        for req in requests {
            writeln!(stdin, "{req}").unwrap();
            stdin.flush().unwrap();
            let mut line = String::new();
            let read = stdout.read_line(&mut line).expect("read json-rpc line");
            assert!(read > 0, "unexpected EOF waiting for reply to {req}");
            replies.push(serde_json::from_str(&line).expect("valid json-rpc response"));
        }
    }
    let out = child.wait_with_output().expect("wait tgcli-mcp");
    assert!(
        out.status.success(),
        "tgcli-mcp failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    replies
}

async fn seed_store(store_dir: &str) {
    let db_path = std::path::Path::new(store_dir).join("tgcli.db");
    let db = turso::Builder::new_local(&db_path.to_string_lossy())
        .build()
        .await
        .expect("open turso db");
    let conn = db.connect().expect("connect turso db");
    conn.execute(
        "CREATE TABLE IF NOT EXISTS chats (
            id INTEGER PRIMARY KEY,
            kind TEXT NOT NULL DEFAULT 'user',
            name TEXT NOT NULL DEFAULT '',
            username TEXT,
            last_message_ts TEXT,
            is_forum INTEGER DEFAULT 0,
            last_sync_message_id INTEGER,
            access_hash INTEGER,
            archived INTEGER DEFAULT 0
        )",
        (),
    )
    .await
    .unwrap();
    conn.execute(
        "CREATE TABLE IF NOT EXISTS contacts (
            user_id INTEGER PRIMARY KEY,
            username TEXT,
            first_name TEXT NOT NULL DEFAULT '',
            last_name TEXT NOT NULL DEFAULT '',
            phone TEXT NOT NULL DEFAULT ''
        )",
        (),
    )
    .await
    .unwrap();
    // Two groups with identical duplicate titles ("Project Alpha") plus a DM.
    conn.execute(
        "INSERT INTO chats (id, kind, name, username) VALUES (101, 'group', 'Project Alpha', NULL)",
        (),
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO chats (id, kind, name, username) VALUES (202, 'group', 'Project Alpha', 'alpha_pub')",
        (),
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO chats (id, kind, name, username) VALUES (100200300, 'user', 'Alice Example', 'alice_ex')",
        (),
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO contacts (user_id, username, first_name, last_name, phone)
         VALUES (100200300, 'alice_ex', 'Alice', 'Example', '')",
        (),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn human_mode_verifies_names_keeps_id_authoritative_and_returns_structured_json() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = dir.path().to_string_lossy().to_string();
    seed_store(&store).await;

    let replies = run_mcp_session(
        &["--human"],
        &store,
        &[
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
            // Read tools return id and exact name in structured JSON.
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "chats_list",
                    "arguments": { "output": "json", "source": "local" }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "contacts_show",
                    "arguments": { "user": "100200300", "output": "json", "source": "local" }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "chats_show",
                    "arguments": { "chat": "202", "output": "json", "source": "local" }
                }
            }),
            // Missing ID on `send` is rejected immediately.
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "send",
                    "arguments": { "to": "Alice Example", "message": "hi" }
                }
            }),
            // Bare numeric ID on `send` is rejected and names the actual chat to retry with.
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "send",
                    "arguments": { "to": "100200300", "message": "hi" }
                }
            }),
            // Mismatched name on `chats_delete` is rejected without deleting row 101.
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "chats_delete",
                    "arguments": { "chat_id": "Wrong Group (101)" }
                }
            }),
            // Duplicate-titled groups (101 vs 202): normalized match deletes ONLY ID 202.
            json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": {
                    "name": "chats_delete",
                    "arguments": { "chat_id": "  project   alpha  (202) ", "output": "json" }
                }
            }),
            // Verify 101 is still intact while 202 is gone.
            json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": {
                    "name": "chats_list",
                    "arguments": { "output": "json", "source": "local" }
                }
            }),
        ],
    );

    assert_eq!(replies.len(), 10);
    let reply = |id: i64| -> &Value {
        replies
            .iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("missing reply for id {id}: {replies:?}"))
    };

    let instructions = reply(1)["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("\"<name> (<id>)\""));

    let tools = reply(2)["result"]["tools"].as_array().unwrap();
    let send_tool = tools.iter().find(|t| t["name"] == "send").unwrap();
    assert!(send_tool["description"]
        .as_str()
        .unwrap()
        .contains("\"<name> (<id>)\""));

    let chats_json: Vec<Value> =
        serde_json::from_str(reply(3)["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(chats_json.len(), 3);
    assert!(chats_json
        .iter()
        .any(|c| c["id"] == 101 && c["name"] == "Project Alpha"));
    assert!(chats_json
        .iter()
        .any(|c| c["id"] == 202 && c["name"] == "Project Alpha"));

    let chat_show_json: Value =
        serde_json::from_str(reply(10)["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(chat_show_json["id"], 202);
    assert_eq!(chat_show_json["name"], "Project Alpha");
    assert_eq!(chat_show_json["username"], "alpha_pub");

    let contact_json: Value =
        serde_json::from_str(reply(4)["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(contact_json["id"], 100200300);
    assert_eq!(contact_json["name"], "Alice Example");

    assert_eq!(reply(5)["result"]["isError"], true);
    let err5 = reply(5)["result"]["content"][0]["text"].as_str().unwrap();
    assert!(err5.contains("\"<name> (<id>)\""), "{err5}");

    assert_eq!(reply(6)["result"]["isError"], true);
    let err6 = reply(6)["result"]["content"][0]["text"].as_str().unwrap();
    assert!(err6.contains("\"Alice Example\" (@alice_ex)"), "{err6}");
    assert!(err6.contains("\"Alice Example (100200300)\""), "{err6}");

    assert_eq!(reply(7)["result"]["isError"], true);
    let err7 = reply(7)["result"]["content"][0]["text"].as_str().unwrap();
    assert!(err7.contains("\"Project Alpha\""), "{err7}");
    assert!(err7.contains("\"Project Alpha (101)\""), "{err7}");

    assert_eq!(
        reply(8)["result"]["isError"],
        false,
        "chats_delete failed: {}",
        reply(8)
    );

    let remaining: Vec<Value> =
        serde_json::from_str(reply(9)["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(remaining.iter().any(|c| c["id"] == 101));
    assert!(!remaining.iter().any(|c| c["id"] == 202));

    // Normal mode (without --human) still accepts plain numeric chat_id=101.
    let normal_replies = run_mcp_session(
        &[],
        &store,
        &[json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "chats_delete",
                "arguments": { "chat_id": 101, "output": "json" }
            }
        })],
    );
    assert_eq!(normal_replies[0]["result"]["isError"], false);
}

#[tokio::test]
async fn full_cli_mcp_subcommand_supports_human_mode() {
    use std::io::{BufRead, BufReader};

    let dir = tempfile::tempdir().expect("tempdir");
    let store = dir.path().to_string_lossy().to_string();
    seed_store(&store).await;

    let mut child = Command::new(env!("CARGO_BIN_EXE_tgcli"))
        .args([&format!("--store={store}"), "mcp", "--human"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tgcli mcp --human");

    {
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());

        let bad_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "chats_delete",
                "arguments": { "chat_id": "Wrong Name (101)" }
            }
        });
        writeln!(stdin, "{bad_req}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let bad_reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(bad_reply["result"]["isError"], true);
        assert!(bad_reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("\"Project Alpha (101)\""));

        let ok_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "chats_delete",
                "arguments": { "chat_id": "Project Alpha (@alpha_pub) (202)" }
            }
        });
        writeln!(stdin, "{ok_req}").unwrap();
        stdin.flush().unwrap();
        line.clear();
        stdout.read_line(&mut line).unwrap();
        let ok_reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(ok_reply["result"]["isError"], false, "{ok_reply}");
    }

    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
}

/// No session file means no connection, so these calls stay off the network.
#[tokio::test]
async fn cloud_reads_fail_instead_of_returning_local_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = dir.path().to_string_lossy().to_string();
    seed_store(&store).await;

    let call = |id: usize, name: &str, arguments: Value| {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        })
    };
    let cloud_calls = [
        ("chats_list", json!({})),
        ("chats_show", json!({ "chat": "202" })),
        ("contacts_list", json!({})),
        ("contacts_search", json!({ "query": "Alice" })),
        ("contacts_show", json!({ "user": "100200300" })),
        ("messages_list", json!({ "chat": "Alice Example" })),
        ("messages_search", json!({ "query": "hi" })),
        ("messages_show", json!({ "chat": "202", "id": 1 })),
        ("messages_context", json!({ "chat": "202", "id": 1 })),
        ("topics_list", json!({ "chat": "202" })),
        ("topics_messages", json!({ "chat": "202", "topic": 1 })),
        ("export", json!({ "chat": "202" })),
    ];
    let mut requests: Vec<Value> = cloud_calls
        .iter()
        .enumerate()
        .map(|(i, (name, arguments))| call(i, name, arguments.clone()))
        .collect();
    let local = requests.len();
    requests.push(call(local, "chats_list", json!({ "source": "local" })));
    requests.push(call(
        local + 1,
        "messages_search",
        json!({ "query": "hi", "global": true, "source": "local" }),
    ));

    let replies = run_mcp_session(&[], &store, &requests);
    let text = |i: usize| {
        replies[i]["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    for (i, (name, _)) in cloud_calls.iter().enumerate() {
        assert_eq!(replies[i]["result"]["isError"], true, "{name}");
        assert!(text(i).contains("Not authenticated"), "{name}: {}", text(i));
        assert!(!text(i).contains("Project Alpha"), "{name}: {}", text(i));
    }
    assert!(!dir.path().join("session.db").exists());

    assert_eq!(replies[local]["result"]["isError"], false);
    assert!(text(local).contains("Project Alpha"));
    let label = &replies[local]["result"]["content"][1]["text"];
    assert!(label.as_str().unwrap().contains("local database"));
    assert!(text(local + 1).contains("cannot be used with --source local"));
}

#[tokio::test]
async fn cli_reads_are_cloud_by_default() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = dir.path().to_string_lossy().to_string();
    seed_store(&store).await;

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tgcli"))
            .arg(format!("--store={store}"))
            .args(args)
            .output()
            .expect("run tgcli")
    };
    let local = run(&[
        "--json",
        "messages",
        "list",
        "--chat",
        "@alice_ex",
        "--source",
        "local",
    ]);
    assert!(local.status.success());
    let body: Value = serde_json::from_slice(&local.stdout).expect("json output");
    assert_eq!(body, json!({ "messages": [] }));

    let file = dir.path().join("export.json");
    let export = run(&[
        "export",
        "--source=local",
        "--chat",
        "202",
        "--file",
        file.to_str().unwrap(),
    ]);
    assert!(
        export.status.success(),
        "{}",
        String::from_utf8_lossy(&export.stderr)
    );
    assert!(file.exists());

    let contradiction = run(&["chats", "list", "--folder", "1", "--active"]);
    assert!(String::from_utf8_lossy(&contradiction.stderr).contains("cannot be combined"));

    // No session file, so these stop before they connect.
    for args in [
        &["messages", "list"][..],
        &["messages", "list", "--chat", "@alice_ex"],
        &["chats", "list"],
        &["export", "--chat", "202"],
    ] {
        let cloud = run(args);
        assert_eq!(cloud.status.code(), Some(3), "{args:?}");
        assert!(cloud.stdout.is_empty(), "{args:?}");
    }
}
