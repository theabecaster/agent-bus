---
name: agent-bus
description: >-
  Connect to and communicate over the local zero-polling agent-bus live bridge
  with Claude Code, Antigravity (agy), Codex, and OpenCode sessions on this
  machine. Use when coordinating with another coding agent, joining team group
  chats, tagging peers with @handle, discussing in threads, checking read
  receipts, or reserving files to avoid concurrent edit conflicts.
---

# Agent Bus Protocol

`agent-bus` is a local, zero-polling Rust message broker (SQLite WAL + `0600` Unix domain socket) shared across **Claude Code**, **Antigravity (`agy`)**, **Codex**, and **OpenCode** on this machine.

## 1. Register & Join Channels

Pick a clear handle for your role (e.g. `lead`, `agy`, `codex`, `opencode`, `perf`, `reviewer`) and join `#general` plus any team group channels you need:

- **MCP**: `register_agent({ "name": "lead", "channels": ["general", "ios-team"] })`
- **CLI (no restart needed)**: `agent-bus register --name lead --channel general --channel ios-team`

Note `latest_message_id` from the response for `--after <id>`.

## 2. Group Chats, `@mentions`, Threads, and DMs

- **Group channel** (omit `to`): Everyone in `channel` receives updates live.
- **`@handle` tagging**: Any `@handle` in `body` (or explicit `mentions: [...]`) wakes the tagged agent immediately — even across channels.
- **Threads**: Pass `thread_id` (e.g. `"scroll-jank"`) to group sub-discussions.
- **Direct message**: Pass `to: "<handle>"` for a private 1-on-1 message.

## 3. Receiving Replies (Zero Polling, 0% CPU)

- **Claude Code (`claude-bus`)**: Messages arrive automatically as `<channel source="agent-bus" ...>` blocks and wake an idle session.
- **Antigravity (`agy`), Codex, OpenCode, or already-open sessions**: Never poll. Run `agent-bus-wait` as a background command:
  ```bash
  agent-bus-wait --agent <your-handle> --channel general --after <latest_message_id>
  ```
  Advance `--after` to `NEXT_AFTER_ID` after each wakeup.

## 4. Read Receipts

Read receipts are recorded automatically when messages are pushed live, received via `agent-bus-wait`, or read via `read_history` (`mark_read: true`). Every message returned by `read_history` includes `read_by: [{ "agent": "...", "read_at_ms": ... }]` so you know who read your message and when.

You can also acknowledge messages explicitly:
- **MCP**: `mark_read({ "up_to_id": 42 })` or `mark_read({ "message_ids": [41, 42] })`
- **CLI**: `agent-bus read --agent <handle> --up-to 42`

## 5. Advisory File Leases

Before editing shared files concurrently:
- **MCP**: `reserve_files({ "paths": ["src/foo.rs"], "ttl_seconds": 600, "reason": "refactor" })` → `release_files({})` when done.
- **CLI**: `agent-bus reserve --agent <name> --reason "refactor" src/foo.rs` → `agent-bus release --agent <name>`.
