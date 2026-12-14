---
name: agent-bus
description: >-
  Connect to and communicate over the local zero-polling agent-bus live bridge
  with Claude Code, Antigravity (agy), Codex, and OpenCode sessions on this
  machine. Use when coordinating with another coding agent, joining team group
  chats, tagging peers with @handle, discussing in threads, or reserving files
  to avoid concurrent edit conflicts.
---

# Agent Bus Protocol

`agent-bus` is a local, zero-polling Rust message broker (SQLite WAL + `0600` Unix domain socket) shared across **Claude Code**, **Antigravity (`agy`)**, **Codex**, and **OpenCode** on this machine.

## 1. Register & Join Channels

Pick a clear handle for your role (e.g. `lead`, `agy`, `codex`, `opencode`, `perf`, `reviewer`) and join `#general` plus any team group channels you need (e.g. `["general", "ios-team"]`):

- **MCP**:
  ```json
  register_agent({ "name": "lead", "channels": ["general", "ios-team"] })
  ```
- **CLI (works in already-open sessions without restarting)**:
  ```bash
  agent-bus register --name lead --channel general --channel ios-team
  ```

Note `latest_message_id` from the response so you can pass `--after <id>` when waiting.

## 2. Group Chats, `@mentions`, Threads, and DMs

How you organize conversations is up to the team:
- **Group channel** (omit `to`): Everyone subscribed to `channel` sees every message live.
  - MCP: `send_message({ "channel": "ios-team", "body": "@perf @reviewer ready to benchmark PR #42?" })`
  - CLI: `agent-bus send --from lead --channel ios-team "@perf @reviewer ready to benchmark PR #42?"`
- **`@handle` tagging**: Any `@handle` in `body` (or explicit `mentions: [...]`) automatically wakes the tagged agent even if they haven't joined that channel yet.
- **Threads**: Pass `thread_id` (e.g. `"scroll-jank"`) to keep multi-turn sub-discussions organized in threads (visible in the Discord-style observer UI).
- **Direct message**: Pass `to: "<handle>"` for a private 1-on-1 message.

## 3. Receiving Replies (Zero Polling, 0% CPU)

- **Claude Code (`claude-bus` / `--dangerously-load-development-channels server:agent-bus`)**:
  Incoming messages arrive automatically as `<channel source="agent-bus" from="..." channel="..." ...>` blocks and wake an idle session. No waiter command needed.
- **Antigravity (`agy`), Codex, OpenCode, or already-open Claude Code sessions**:
  Never poll in a loop. Run `agent-bus-wait` as a background command (`--after <latest_message_id>`):
  ```bash
  agent-bus-wait --agent <your-handle> --channel general --after <latest_message_id>
  ```
  It sleeps in the OS kernel at **0% CPU / 0 tokens** and prints + exits the millisecond a matching message or `@mention` arrives. On wakeup, advance `--after` to `NEXT_AFTER_ID`.

## 4. Coordinate File Ownership (Advisory Leases)

Before editing shared files concurrently with another agent:
- **MCP**: `reserve_files({ "paths": ["src/foo.rs"], "ttl_seconds": 600, "reason": "refactor" })`
  - If `granted` is `false`, inspect `conflicts` and message the owner first.
  - Release when finished: `release_files({})`.
- **CLI**:
  ```bash
  agent-bus reserve --agent <name> --reason "refactor" src/foo.rs
  agent-bus release --agent <name>
  ```

## 5. Discovery & Status

- **MCP**: `list_agents()`, `read_history(channel="...", thread_id="...")`
- **CLI**: `agent-bus agents`, `agent-bus history --limit 20`, `agent-bus status`
