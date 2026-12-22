# tgcli

Telegram CLI tool in **pure Rust** using [grammers](https://github.com/Lonami/grammers) (MTProto). No TDLib, no C/C++ dependencies. `cargo build` and done.

## Quick Install

### Homebrew (macOS/Linux)

```bash
brew install dgrr/tgcli/tgcli
```

### Shell Script

```bash
curl -fsSL https://raw.githubusercontent.com/dgrr/tgcli/main/install.sh | bash
```

### Build from Source

```bash
cargo build --release
cp target/release/tgcli target/release/tgcli-mcp /usr/local/bin/
```

To install only the MCP server binary (without CLI subcommands):

```bash
cargo install --path . --bin tgcli-mcp
```

## Features

- **Auth**: Phone → code → 2FA authentication
- **Sync**: Incremental sync with checkpoints, stored locally in turso
- **Chats**: List, search, create, join/leave, archive, pin, mute
- **Messages**: List, search (local + global API), send, edit, delete, forward, download
- **Contacts**: List and search from local DB
- **Admin**: Ban, kick, promote, demote group members (`tgcli chats ban|kick|promote|demote`)
- **Read**: Mark messages as read
- **Stickers**: List, search, send stickers (`tgcli send --sticker`)
- **Polls**: Create polls
- **Profile**: Show and update your profile
- **Folders**: Create and manage chat folders
- **Output**: Text, markdown or `--json`
- **Agents**: Chats by `@username` or name, JSON errors, a built-in agent skill (`tgcli skill install`), and an MCP server (`tgcli mcp` or standalone `tgcli-mcp`)

## Quick Start

```bash
# Authenticate
tgcli auth

# Sync messages (incremental by default)
tgcli sync

# List chats
tgcli chats list

# Search messages locally
tgcli messages search "hello"

# Search messages globally (Telegram API)
tgcli messages search --global "hello"

# Send a message
tgcli send --to @alice --message "Hello!"

# Download media from a message
tgcli messages download --chat @alice --id <msg_id>
```

tgcli logs in through a shared, built-in Telegram app. For anything long running, create your own at https://my.telegram.org and set `TGCLI_API_ID` and `TGCLI_API_HASH` (both, before `tgcli auth`).

## Bots and Inline Buttons

Drive bots that reply with inline keyboards, such as search bots that send a
file when you tap a result. These commands talk to Telegram directly, so they
work without a prior `sync`.

```bash
# Newest messages straight from Telegram (skips the local database)
tgcli messages latest --chat @somebot --limit 10

# List a message's inline buttons (index, kind, callback data or URL)
tgcli messages buttons --chat @somebot --id <msg_id>

# Press a callback button by index, or by raw callback data (URL-safe base64)
tgcli messages click --chat @somebot --id <msg_id> --button <index>
tgcli messages click --chat @somebot --id <msg_id> --data <base64>

# Press, then wait for the bot's reply and download its file
tgcli messages click --chat @somebot --id <msg_id> --button <index> \
    --download --wait 45 --dest ./downloads
```

Bots that take a while may not answer the button press in time
(`BOT_RESPONSE_TIMEOUT`). tgcli treats the press as delivered and still waits
for the reply when `--wait` or `--download` is set.

## Sync Behavior

- **First run**: Fetches all chats + last 50 messages per chat (configurable with `--messages-per-chat`)
- **Subsequent runs**: Pure incremental sync, only fetches new messages since last checkpoint

```bash
# Default incremental sync
tgcli sync

# Sync with 100 messages per new chat
tgcli sync --messages-per-chat 100

# Sync with progress suppressed
tgcli sync --no-progress

# Output as JSONL stream
tgcli sync --stream
```

## Using tgcli from coding agents

`tgcli skill install` writes a skill (`SKILL.md`) that teaches coding agents how to use tgcli. By default it installs for every agent it finds in your home directory (Claude Code, Codex, OpenCode, Pi and `~/.agents`). Pick some with `--agent claude --agent codex`, or a folder with `--dir`. Run it again after upgrading tgcli to update the skill; `tgcli skill show` prints it.

### MCP server

Two ways to run the stdio MCP server:

- **`tgcli-mcp`** (standalone binary): runs only the MCP server and rejects all CLI subcommands. Install only `tgcli-mcp` when you want agents restricted to MCP tools instead of running CLI commands directly.
- **`tgcli mcp`**: starts the same MCP server from the full CLI binary.

Each allowed CLI command becomes a tool (`messages_list`, `messages_search`, `send`, `chats_show`, ...) with the same arguments as the flags. Add it to your client:

```json
{ "mcpServers": { "tgcli": { "command": "tgcli-mcp" } } }
```

Or with the full binary:

```json
{ "mcpServers": { "tgcli": { "command": "tgcli", "args": ["mcp"] } } }
```

For Claude Code: `claude mcp add tgcli -- tgcli-mcp` (or `tgcli mcp`). Pass `--store <DIR>` to use another account. Pass `--human` (`tgcli-mcp --human` or `tgcli mcp --human`) to require `"<name> (<id>)"` targets (such as `"Alice Example (100200300)"`) on acting/write tools and verify the name against Telegram before running. Results are markdown unless a call sets `output` to `json` or `text`. `daemon`, `clear`, `wipe`, `messages export`, `auth password` and `auth logout` are left out.

For bulk reads across chats, use `messages_search` with filters (`from: "me"`, `chat`, `after`/`before`/`today`/`yesterday`, with or without a text query) or `messages_list` with a higher `limit`, after `sync` or `messages_fetch`.

What makes it easier to drive from scripts and agents:

- `--chat`, `--to`, `--user`, `--from` and `--ignore` take an ID, an `@username` or an exact chat name from the local database.
- Output is text by default; `--output markdown` reads best for agents, `--json` (short for `--output json`) is there for exact fields. `TGCLI_OUTPUT` and `TGCLI_STORE` set the defaults. Without a terminal there are no progress lines or prompts.
- With JSON output, errors are one JSON line on stderr. Exit codes: 1 error, 2 bad arguments, 3 not logged in.
- `send --message -` reads the message from stdin.
- Login works in steps, one command each: `tgcli auth start --phone <PHONE>`, `tgcli auth code <CODE>`, then `tgcli auth password` with the 2FA password on stdin. Plain `tgcli auth` still asks interactively, and fails at once without a terminal.
- `clear`/`wipe` need `--yes` when there is no terminal.

## Daemon (Optional)

The `daemon` command is **optional** and only needed for real-time message capture.

**When to use `sync` (most use cases):**
- Periodic message fetching (cron, on-demand)
- Catching up on missed messages
- One-time data export
- CLI workflows and scripts

**When to use `daemon`:**
- Instant notifications as messages arrive
- Real-time message processing pipelines
- Live message streaming to external systems
- Continuous monitoring of specific chats

```bash
# Start daemon (listens for real-time updates)
tgcli daemon

# Daemon with JSONL output (for pipelines)
tgcli daemon --stream

# Skip background sync (pure real-time only)
tgcli daemon --no-backfill

# Ignore specific chats or all channels
tgcli daemon --ignore 123456789 --ignore-channels
```

The daemon maintains a persistent connection to Telegram and stores messages instantly as they arrive. By default, it also runs a background incremental sync to catch any messages that arrived while offline.

## Architecture

```
src/
  lib.rs           Shared CLI and MCP runtime
  main.rs          `tgcli` CLI entry point
  bin/
    tgcli_mcp.rs   `tgcli-mcp` standalone MCP-only entry point
  cmd/             Command handlers
    auth.rs        Phone -> code -> 2FA
    mcp.rs         MCP stdio server and tool registry
    sync.rs        Incremental/full sync
    chats.rs       List/search/create/join/leave/archive/pin/mute
    messages.rs    List/search/send/edit/delete/forward/download/buttons
    send.rs        Send text/files/voice/video
    contacts.rs    List/search contacts
    read.rs        Mark as read
    stickers.rs    List/search/send stickers
    polls.rs       Create polls
    profile.rs     Show/update profile
    folders.rs     Create/delete folders
    users.rs       Show/block/unblock users
    typing.rs      Send typing indicator
    completions.rs Shell completions
  store/           turso (libSQL) storage
  tg/              grammers client wrapper
  app/             App struct + business logic
  out/             Output formatting
```

## Storage

- Session: `~/.tgcli/session.db` (grammers SqliteSession)
- Data: `~/.tgcli/tgcli.db` (chats, contacts, messages)

Multi-account support via `--store`:
```bash
tgcli --store ~/.tgcli-work sync
tgcli --store ~/.tgcli-personal sync
```

Reset local database (keeps session):
```bash
tgcli wipe        # Asks for confirmation
tgcli wipe --yes  # Skip confirmation
```

## Shell Completions

```bash
# Bash
tgcli completions bash > /etc/bash_completion.d/tgcli

# Zsh
tgcli completions zsh > ~/.zfunc/_tgcli

# Fish
tgcli completions fish > ~/.config/fish/completions/tgcli.fish
```

## Why Rust?

The Go version (`tgcli-go`) uses TDLib (C++), requiring complex cross-compilation and system dependencies. `tgcli` is pure Rust: zero C/C++ deps, single `cargo build`, tiny binary.

Uses [turso](https://github.com/tursodatabase/libsql) for database storage (a pure Rust libSQL implementation with no native compilation required.

## License

MIT
