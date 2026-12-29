---
name: tgcli
description: Read, search and send Telegram messages from the command line with tgcli. Use when the user asks to check, summarize, search, reply to or send Telegram messages, list Telegram chats, contacts, groups, channels or forum topics, download Telegram media, or manage Telegram chats and folders.
---

# tgcli

`tgcli` is a Telegram client CLI. It reads and searches either a local
database filled by `sync` (the default) or Telegram itself
(`--source cloud`), and talks to Telegram for anything that sends or changes
something.

## Before you start

1. Check the session: `tgcli auth status`. Any command that needs
   Telegram exits with code 3 when the session is not logged in.
2. If it says you are not authenticated, log in with the steps below. Ask the user for
   each value; never guess or reuse one.
3. For current data, add `--source cloud` to a read. It needs no sync. Or
   pull recent data with `tgcli sync --quiet`: without `--source cloud`, reads
   only see what was synced or read before.

## Logging in

```bash
tgcli auth start --phone +34600000000   # "Login code sent ..."
tgcli auth code 12345                   # "Logged in as ..." or "Two-factor password required (hint: ...)"
printf '%s\n' "$PASSWORD" | tgcli auth password   # only when 2FA is on
```

- Ask the user for their phone number, then for the code Telegram sends to
  their Telegram app. A wrong code can be retried with `auth code`.
- For 2FA, ask the user for the password and pass it on stdin only, never as
  an argument. Do not store, log or repeat it. Show them the hint if useful.
- If the code expired, start again with `auth start`. A pending login is kept
  in `<store>/login.json` until it finishes.
- A user at a terminal can instead run `tgcli auth`, which asks for all of it.

## Rules

- Ask the user before anything that others can see or that cannot be undone:
  sending, replying, forwarding, editing, deleting, reacting, joining or
  leaving chats, banning, blocking, pressing bot buttons, `wipe`, `clear`. Show them the exact text
  and recipient first.
- Output is text by default. Add `--output markdown` when reading chats and
  messages; it is the easiest format to read. Use `--json` only when you must
  pick exact fields out of the result.
- Errors go to stderr as `Error: ...` (one JSON line with `--json`).
  Exit codes: 0 ok, 1 error, 2 bad arguments, 3 not authenticated.
- No command waits for input when there is no terminal: no progress lines,
  no prompts. `clear` and `wipe` need `--yes`.

## Naming chats and people

`--chat`, `--to`, `--user`, `--from` and `--ignore` take any of:

- a numeric ID: `--chat 1234567890` (marked IDs such as `-1001234567890`
  from other Telegram tools also work)
- an `@username`: `--to @alice`
- an exact chat or contact name (case-insensitive): `--chat "Project Alpha"`

Names are looked up in the local database, or on Telegram with
`--source cloud`. If a name matches several chats,
the error lists their IDs; pick one and pass it. If nothing matches, run
`tgcli sync` or find the chat with `tgcli chats list --query <text>`.

## Reading

```bash
tgcli chats list --limit 20 --output markdown        # recent chats
tgcli chats list --query alpha                # filter local chats by name
tgcli chats show --chat @alice                # one chat
tgcli messages list --chat @alice --limit 30 --output markdown
tgcli messages list --chat "Project Alpha" --since yesterday --output markdown
tgcli messages list --today --ignore-channels --output markdown   # all chats, today
tgcli messages search "invoice" --output markdown    # local search
tgcli messages search "invoice" --chat @alice --from @bob
tgcli messages search "invoice" --source cloud    # search on Telegram
tgcli messages list --chat @alice --source cloud  # live, no sync
tgcli messages show --chat @alice --id 4567
tgcli messages context --chat @alice --id 4567 --before 5 --after 5 --output markdown
tgcli messages fetch --chat @alice --limit 200       # backfill older history
tgcli topics list --chat "Dev Forum"          # forum topics
tgcli topics messages --chat "Dev Forum" --topic 42 --output markdown
tgcli contacts list
tgcli contacts search --query alice
tgcli users show --user @alice
tgcli chats members --chat "Project Alpha"
tgcli chats search "rust"                     # find public chats on Telegram
tgcli drafts list
tgcli folders list
tgcli stickers list
tgcli profile show
```

`--source cloud` works on `chats list|show`, `contacts`, `messages
list|search|show|context`, `topics` and `export`. If it fails, tell the user
before you use local data instead: local data can be stale. If it prints
`Note: Incomplete`, narrow it with `--chat`, `--after` or `--before`, or say
what is missing.

Time flags (`--since`, `--until`, `--after`, `--before` on `messages list`)
take RFC3339, `YYYY-MM-DD`, `today`, `yesterday` or `"2 days ago"`.

## Sending

```bash
tgcli send --to @alice --message "On my way"
printf 'Line one\nLine two\n' | tgcli send --to @alice --message -   # body from stdin
tgcli send --to @alice --message "**bold**" --parse-mode markdown
tgcli send --to @alice --message "Agreed" --reply-to 4567
tgcli send --to "Dev Forum" --topic 42 --message "Deployed"
tgcli send --to @alice --file report.pdf --caption "Q3 report"
tgcli send --to @alice --photo chart.png
tgcli send --to @alice --message "Standup" --schedule 2026-03-01T09:00:00Z
tgcli send --to @alice --message "Ping" --schedule-in 3600
tgcli messages edit --chat @alice --id 4567 --text "Fixed typo"
tgcli messages forward --chat @alice --id 4567 --to @bob
tgcli messages react --chat @alice --id 4567 --emoji "👍"
tgcli messages download --chat @alice --id 4567 --dest ./downloads
tgcli messages delete --chat @alice --id 4567        # deletes for everyone
tgcli read --chat @alice                             # mark as read
tgcli typing --chat @alice
tgcli polls create --chat "Team" --question "Lunch?" --option Pizza --option Sushi
tgcli polls vote --chat "Team" --id 890 --option 0
```

`send` prints where it sent; with `--json` you get the new message ID.

## Bots and inline buttons

These read and press buttons over the network, so they need no sync.

```bash
tgcli messages latest --chat @somebot --limit 5     # newest messages, live
tgcli messages buttons --chat @somebot --id 4567    # index, kind, data or URL
tgcli messages click --chat @somebot --id 4567 --button 0
tgcli messages click --chat @somebot --id 4567 --data <base64>   # raw callback data
tgcli messages click --chat @somebot --id 4567 --button 2 --wait 20   # print the reply
tgcli messages click --chat @somebot --id 4567 --button 2 --download --dest ./downloads
```

`click` presses callback buttons only; for url buttons, `buttons` shows the
link. With `--wait` or `--download` it waits for the bot's next message and
lists it under `new_messages`. A bot that answers late is not an error: the
press still arrived (`"answered": false`).

## Managing chats

```bash
tgcli chats archive --chat @alice          # also unarchive, pin, unpin
tgcli chats mute --chat "Noisy Group" --duration 8h
tgcli chats unmute --chat "Noisy Group"
tgcli chats create --name "Project Alpha" --type group
tgcli chats join --link https://t.me/+AbCdEf   # or --username somechannel
tgcli chats leave --chat "Old Group"
tgcli chats invite-link --chat "Project Alpha"
tgcli chats ban --chat "Project Alpha" --user @spammer   # also add, kick, unban, promote, demote
tgcli chats delete <CHAT_ID>               # local database only
tgcli folders create --name Work
tgcli folders add --chat "Project Alpha" --folder 3
tgcli users block --user @spammer
tgcli profile set --bio "Hello"
tgcli drafts clear --chat @alice
```

## Sync, export and the daemon

```bash
tgcli sync                       # incremental sync of chats and recent messages
tgcli sync --quiet               # one summary line on stderr
tgcli sync                # summary as JSON
tgcli sync chats                 # chat list only
tgcli sync msgs --chat @alice    # messages for chats already in the database
tgcli sync --download-media      # also save media under <store>/media
tgcli export --chat @alice --format html --file alice.html
tgcli messages export --chat @alice --format csv > alice.csv
tgcli daemon --stream            # stay connected, print new messages as JSONL
tgcli daemon-service install     # run the daemon in the background (systemd or launchd)
tgcli daemon-service status
```

The daemon keeps the database current while it runs, so local reads need no sync.

## Accounts and storage

Each store directory is one Telegram account. The default is `~/.tgcli`
(`session.db` for the login, `tgcli.db` for synced data, `media/` for files).

```bash
tgcli --store ~/.tgcli-work chats list
export TGCLI_STORE=~/.tgcli-work      # same, for every command
export TGCLI_OUTPUT=json              # default output format
```

## Maintenance

```bash
tgcli auth status
tgcli auth logout                # then `auth start` to log in as someone else
tgcli clear --yes                # empty the local database, keep the login
tgcli wipe --yes                 # delete tgcli.db, keep the login
tgcli skill install              # install this guide for detected coding agents
tgcli skill show                 # print this guide
tgcli mcp                        # serve these commands as MCP tools; reads are cloud by default
tgcli completions zsh
tgcli version
```
