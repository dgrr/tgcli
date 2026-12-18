---
name: tgcli
description: Read, search and send Telegram messages from the command line with tgcli. Use when the user asks to check, summarize, search, reply to or send Telegram messages, list Telegram chats, contacts, groups, channels or forum topics, download Telegram media, or manage Telegram chats and folders.
---

# tgcli

`tgcli` is a Telegram client CLI. It syncs chats and messages into a local
database, reads and searches that database offline, and talks to Telegram for
anything that sends or changes something.

## Before you start

1. Check the session: `tgcli auth status --json`. Any command that needs
   Telegram exits with code 3 when the session is not logged in.
2. If `"authenticated": false`, log in with the steps below. Ask the user for
   each value; never guess or reuse one.
3. Pull recent data: `tgcli sync --quiet`. Reads (`chats list`,
   `messages list`, `messages search`) only see what was synced.

## Logging in

```bash
tgcli auth start --phone +34600000000 --json   # {"status":"code_sent",...}
tgcli auth code 12345 --json                   # {"status":"logged_in",...}
                                               # or {"status":"password_required","hint":"..."}
printf '%s\n' "$PASSWORD" | tgcli auth password --json   # only when 2FA is on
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
  leaving chats, banning, blocking, `wipe`, `clear`. Show them the exact text
  and recipient first.
- Use `--json` when you need IDs or fields. Use `--output markdown` when you
  only need to read text; it is shorter.
- Errors go to stderr. With `--json` they are one line:
  `{"error":"...","exit_code":1}`. Exit codes: 0 ok, 1 error, 2 bad arguments
  (plain-text usage message), 3 not authenticated.

## Naming chats and people

`--chat`, `--to`, `--user`, `--from` and `--ignore` take any of:

- a numeric ID: `--chat 1234567890` (marked IDs such as `-1001234567890`
  from other Telegram tools also work)
- an `@username`: `--to @alice`
- an exact chat or contact name (case-insensitive): `--chat "Project Alpha"`

Names are looked up in the local database. If a name matches several chats,
the error lists their IDs; pick one and pass it. If nothing matches, run
`tgcli sync` or find the chat with `tgcli chats list --query <text> --json`.

## Reading

```bash
tgcli chats list --limit 20 --output markdown        # recent chats
tgcli chats list --query alpha --json                # filter local chats by name
tgcli chats show --chat @alice --json                # one chat
tgcli messages list --chat @alice --limit 30 --output markdown
tgcli messages list --chat "Project Alpha" --since yesterday --output markdown
tgcli messages list --today --ignore-channels --output markdown   # all chats, today
tgcli messages search "invoice" --output markdown    # local search
tgcli messages search "invoice" --chat @alice --from @bob --json
tgcli messages search "invoice" --global --json      # Telegram server search
tgcli messages show --chat @alice --id 4567 --json
tgcli messages context --chat @alice --id 4567 --before 5 --after 5 --output markdown
tgcli messages fetch --chat @alice --limit 200       # backfill older history
tgcli topics list --chat "Dev Forum" --json          # forum topics
tgcli topics messages --chat "Dev Forum" --topic 42 --output markdown
tgcli contacts list --json
tgcli contacts search --query alice --json
tgcli users show --user @alice --json
tgcli chats members --chat "Project Alpha" --json
tgcli chats search "rust" --json                     # find public chats on Telegram
tgcli drafts list --json
tgcli folders list --json
tgcli stickers list --json
tgcli profile show --json
```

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

`send --json` prints the new message ID: `{"sent":true,"to":123,"id":4568}`.

## Managing chats

```bash
tgcli chats archive --chat @alice          # also unarchive, pin, unpin
tgcli chats mute --chat "Noisy Group" --duration 8h
tgcli chats unmute --chat "Noisy Group"
tgcli chats create --name "Project Alpha" --type group
tgcli chats join --link https://t.me/+AbCdEf   # or --username somechannel
tgcli chats leave --chat "Old Group"
tgcli chats invite-link --chat "Project Alpha"
tgcli chats ban --chat "Project Alpha" --user @spammer   # also kick, unban, promote, demote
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
tgcli sync --json                # summary as JSON
tgcli sync chats                 # chat list only
tgcli sync msgs --chat @alice    # messages for chats already in the database
tgcli sync --download-media      # also save media under <store>/media
tgcli export --chat @alice --format html > alice.html
tgcli messages export --chat @alice --format csv > alice.csv
tgcli daemon --stream            # stay connected, print new messages as JSONL
tgcli daemon-service install     # run the daemon in the background (systemd or launchd)
tgcli daemon-service status
```

The daemon keeps the database current while it runs, so reads need no sync.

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
tgcli auth status --json
tgcli auth logout                # then `auth start` to log in as someone else
tgcli clear --yes                # empty the local database, keep the login
tgcli wipe --yes                 # delete tgcli.db, keep the login
tgcli skill install              # install this guide for detected coding agents
tgcli skill show                 # print this guide
tgcli completions zsh
tgcli version
```

`clear` and `wipe` refuse to run without `--yes` when there is no terminal or
output is JSON.
