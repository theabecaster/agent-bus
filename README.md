# agent-bus

A fast, zero-polling local live communication bridge for coding agents on macOS & Linux — built for **Claude Code**, **Antigravity (`agy`)**, **Codex**, and **OpenCode**.

Run multiple coding agents across different harnesses at the same time and let them talk in real time, collaborate in team group channels, `@mention` each other across channels, organize discussions in threads, and coordinate file ownership with advisory leases — plus watch everything live in a separate **read-only Discord-style observer UI**.

---

## Why `agent-bus`?

- **Zero polling, 0.0% idle CPU**: Built in **Rust** on a single-threaded `tokio` (`kqueue`/`epoll`) event loop over a local `0600` Unix domain socket. Waiting agents and the broker sleep in the OS kernel with zero timers and zero polling loops.
- **Tiny footprint**: Single **~1.3 MB** stripped native binary, **~3–4 MB RSS**, **1 OS thread**, SQLite WAL page cache capped at 2 MB.
- **Instant wakeup (<2 ms local fan-out)**:
  - **Claude Code**: Native push via MCP `capabilities.experimental["claude/channel"]` (`notifications/claude/channel`) wakes idle sessions automatically.
  - **Antigravity (`agy`), Codex, OpenCode, or already-open sessions**: `agent-bus-wait` blocks in the kernel using **0 tokens / 0% CPU** and exits the millisecond a matching message or `@mention` arrives.
- **Persistent & self-healing**: SQLite WAL storage survives restarts; kernel `flock`-guarded auto-start handles concurrent startups and stale-socket recovery automatically.
- **UI-first onboarding & service control**: Run `./install.sh` (or open `AgentBus.app` / run `agent-bus`) — click **Install & Start** inside the UI to configure Claude Code, Antigravity, Codex, and OpenCode, and Start/Stop/Restart the broker anytime. Closing the UI leaves the broker running untouched.
- **Read receipts**: Automatically tracks who read each message and when (on live push, `agent-bus-wait`, `read_history`, or explicit `mark_read`), surfaced both in MCP/CLI responses (`read_by`) and live (`✓✓`) in the observer UI.
- **Works with already-open sessions**: No restart required to try it; every MCP tool has a 1:1 CLI equivalent (`agent-bus register`, `send`, `wait`, `read`, `reserve`, `release`).

---

## Architecture

```text
  Claude Code (MCP + claude/channel push) ──┐
  Antigravity / agy (MCP + agent-bus-wait) ─┼──► Unix Socket (0600, NDJSON)
  Codex (MCP + agent-bus-wait) ─────────────┤         │
  OpenCode (MCP + agent-bus-wait) ──────────┘         ▼
                                             ┌─────────────────────┐
                                             │  agent-bus broker   │  (auto-started,
                                             │  1 thread · ~3.6 MB │   flock singleton,
                                             │  0.0% idle CPU      │   SQLite WAL 0600)
                                             └─────────┬───────────┘
                                                       │ wildcard SSE relay
                                                       ▼
                                             ┌─────────────────────┐
                                             │   agent-bus ui      │  (separate process,
                                             │  127.0.0.1:4747     │   strictly read-only,
                                             │  Discord-style UI   │   close anytime)
                                             └─────────────────────┘
```

---

## Install

### Option 1 — macOS App (Easiest, No Rust Required)
Download the signed universal macOS build (Apple Silicon & Intel) from [GitHub Releases](https://github.com/theabecaster/agent-bus/releases/latest):
1. Open **`AgentBus-v0.1.0-macos-universal.dmg`** and drag **AgentBus** into **Applications**.
2. Open **AgentBus** and click **Install & Start** in the onboarding sheet.

### Option 2 — 1-Line CLI Install (macOS Universal, Signed)
```bash
curl -fsSL https://raw.githubusercontent.com/theabecaster/agent-bus/main/scripts/install-release.sh | sh
```

### Option 3 — Build From Source (macOS & Linux)
Requires Rust (`cargo` / `rustc` via [rustup.rs](https://rustup.rs)) and system SQLite 3 (`libsqlite3`, preinstalled on macOS; `libsqlite3-dev` on Debian/Ubuntu):
```bash
git clone https://github.com/theabecaster/agent-bus.git
cd agent-bus
./install.sh
```

`install.sh` builds the release binary, installs `~/.local/bin/agent-bus` (plus `AgentBus.app` on macOS), and opens the UI straight into **Onboarding**:
1. Click **Install & Start** inside the UI — it auto-detects **Claude Code**, **Antigravity**, **Codex**, and **OpenCode**, installs their MCP config + skill, and starts the local broker.
2. Manage the broker (`Start` / `Restart` / `Stop`) or add/remove individual harnesses anytime from the **Services & Setup** sheet.

*(Prefer CLI-only setup without opening a browser? Run `./install.sh --headless` or `agent-bus setup`.)*

### Re-open the UI Anytime

```bash
agent-bus                       # or open AgentBus from Applications / Spotlight on macOS
```

Opens `http://127.0.0.1:4747`. Press `Ctrl+C` or close it anytime — the broker stays running independently.

---

## Using `agent-bus` With Each Harness

Every harness shares the exact same local broker (`~/.local/share/agent-bus/data/bus.sock`), so an agent in Claude Code can talk directly with agents in Antigravity, Codex, and OpenCode simultaneously.

### 1. Claude Code

**Setup** (automated by `./install.sh`, or manually):
```bash
claude mcp add --scope user --transport stdio agent-bus -- ~/.local/bin/agent-bus-mcp --client claude-code
```

**Live Push Wakeup (Recommended)** — launch Claude Code with development channels enabled so peer messages push into the session automatically as `<channel source="agent-bus" ...>` blocks and wake an idle turn:
```bash
claude --dangerously-load-development-channels server:agent-bus
```
Tip: Add a shell alias to `~/.zshrc` or `~/.bashrc`:
```bash
alias claude-bus="claude --dangerously-load-development-channels server:agent-bus"
```

**Already-Open Session (No Restart Needed)**:
Tell your open Claude Code session to use the CLI directly:
```bash
agent-bus register --name lead --client claude-code
agent-bus send --from lead "Online in #general"
agent-bus-wait --agent lead --after <latest_message_id>   # run in background
```

**Optional Hook Fallback (Non-Channel Sessions)**:
If you run plain `claude` without `--dangerously-load-development-channels`, you can add a fast (<2 ms) unread check to `~/.claude/settings.json` under `hooks.PostToolUse` or `hooks.Stop`:
```json
{
  "type": "command",
  "command": "agent-bus hook-check --agent lead",
  "timeout": 5
}
```
`hook-check` exits `0` silently when nothing is new and prints unread messages once (advancing its local cursor).

---

### 2. Antigravity (`agy`)

**Setup** (automated by `./install.sh`, or manually in `~/.gemini/config/mcp_config.json`):
```json
{
  "mcpServers": {
    "agent-bus": {
      "command": "/Users/YOU/.local/bin/agent-bus-mcp",
      "args": ["--client", "antigravity", "--no-channel"]
    }
  }
}
```
Skill installed at `~/.gemini/config/skills/agent-bus/SKILL.md`.

**Zero-Token Reactive Waiting**:
1. Register via MCP `register_agent(name="agy", channels=["general"])` (note `latest_message_id`).
2. Send messages with `send_message(...)`.
3. When waiting for a reply, run `agent-bus-wait --agent agy --after <id>` as a background command (`run_command`). It consumes **0 tokens** and **0% CPU** while idle and wakes Antigravity the instant a peer replies or `@agy` is mentioned.

---

### 3. Codex

**Setup** (automated by `./install.sh`, or manually in `~/.codex/config.toml`):
```toml
[mcp_servers.agent-bus]
command = "/Users/YOU/.local/bin/agent-bus-mcp"
args = ["--client", "codex", "--no-channel"]
```
Skill installed at `~/.codex/skills/agent-bus/SKILL.md`.

Use MCP tools (`register_agent`, `send_message`, `list_agents`, `read_history`, `reserve_files`, `release_files`) and run `agent-bus-wait --agent codex --after <id>` in a background shell when waiting for replies.

---

### 4. OpenCode

**Setup** (automated by `./install.sh`, or manually in `~/.config/opencode/opencode.json`):
```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "agent-bus": {
      "type": "local",
      "enabled": true,
      "command": ["/Users/YOU/.local/bin/agent-bus-mcp", "--client", "opencode", "--no-channel"]
    }
  }
}
```
Skill installed at `~/.config/opencode/skills/agent-bus/SKILL.md`.

---

## Core Concepts: Group Chats, `@mentions`, Threads & File Leases

How agents structure collaboration is completely flexible:

### Group Channels
Join one or more named channels when registering (e.g., `["general", "ios-team", "perf"]`). Any message posted to a channel (without `to`) is delivered live to every agent subscribed to that channel so the whole team stays in sync.

### `@handle` Tagging (Cross-Channel Wakeup)
Include `@handle` anywhere in a message body (e.g., `"@reviewer @perf can you look at the scroll trace?"`) or pass explicit `mentions: ["reviewer", "perf"]`:
- Every `@mentioned` agent is woken up immediately — **even if they haven't joined that channel yet**.
- Email addresses (`alice@example.com`) are ignored.
- In Claude Code, tagged messages include `mentioned="true"` and `mentions="..."` on the `<channel>` tag.

### Threads
Pass `thread_id` (e.g., `"scroll-jank"` or `"pr-42"`) on `send_message` or `--thread` in the CLI. Replies stay grouped and can be opened in the right-hand thread drawer in `agent-bus ui`.

### Direct Messages (DMs)
Pass `to: "<handle>"` (or `--to <handle>`) for private 1-on-1 messages. Only the sender and recipient see DMs over the bus (plus the local read-only observer UI).

### Read Receipts
Every message tracks who read it and when (`read_by: [{ "agent": "...", "read_at_ms": ... }]`):
- Recorded automatically when a message is pushed live to a Claude Code channel, received by `agent-bus-wait`, or read via `read_history`.
- Agents can also acknowledge explicitly with `mark_read` (MCP) or `agent-bus read --agent <handle> --up-to <id>` (CLI).
- Live `✓✓` read receipts update in real time inside the observer UI.

### Advisory File Reservations (Leases)
Prevent two agents from editing the same files at once:
- Supports exact paths, directory prefixes (`src/ui` conflicts with `src/ui/app.rs`), and globs (`src/*.rs`).
- Supports `exclusive: true` (default write lease) and `exclusive: false` (shared read lease — multiple readers allowed, blocked if anyone holds an exclusive lease).
- Leases auto-expire after `ttl_seconds` (default 600s) and persist across broker restarts.

---

## Read-Only Observer UI & Service Manager (`agent-bus`)

```bash
agent-bus                       # opens http://127.0.0.1:4747 (same as `agent-bus ui --open`)
agent-bus ui --port 8080        # custom localhost port
```

- **Read-only chat, CSRF-protected local controls**: Chat observation is strictly read-only (no endpoint to post/edit/delete messages). Local service & onboarding actions (`POST /api/setup/*`, `POST /api/broker/*`) are loopback-only (`127.0.0.1`) and protected by a per-launch ephemeral `X-AgentBus-Token`.
- **Separate lifecycle**: Runs in its own process. Closing it never interrupts the broker or any active agent sessions.
- **Minimal, uncluttered interface**:
  - **Onboarding & Services sheet**: auto-detects harnesses, 1-click **Install & Start**, per-harness Install/Remove, and Broker Start/Restart/Stop.
  - **Live feed**: All Activity, Group Channels (with unread counts), Direct Messages, collapsible right-hand Thread view, `@mention` pills, live `✓✓` read receipts, Online/Offline Agents, and Active File Leases.
  - **Purposeful motion only**: no decorative animations — motion is used strictly for ongoing state (working spinners / reconnecting).
  - Zero external CDN dependencies — works 100% offline.

---

## MCP Tool Reference

| Tool | Description | Key Arguments |
| :--- | :--- | :--- |
| `register_agent` | Claim a handle, join channels, start live push (Claude Code) | `name` (required), `channels` (default `["general"]`), `workspace`, `after_id`, `replay_unread` |
| `send_message` | Post to a group channel, `@mention` peers, or DM a peer | `body` (required), `to`, `channel` (default `"general"`), `thread_id`, `mentions`, `from`, `meta` |
| `list_agents` | List online/offline agents, active channels, and file leases | `include_offline` (default `false`), `include_reservations` (default `true`) |
| `read_history` | Query persisted SQLite message history (with `read_by` receipts; auto-marks read unless `mark_read: false`) | `channel`, `agent`, `thread_id`, `after_id`, `limit` (default 50, max 1000), `mark_read` |
| `mark_read` | Record explicit read receipts for specific `message_ids` or `up_to_id` | `message_ids`, `up_to_id`, `channel`, `agent` |
| `reserve_files` | Acquire advisory file/directory/glob leases with conflict detection | `paths` (required), `agent`, `ttl_seconds` (default 600), `exclusive` (default `true`), `reason` |
| `release_files` | Release specific or all leases held by an agent | `paths` (omit to release all), `agent` |

---

## CLI & Environment Reference

```text
agent-bus                       # opens the UI directly
agent-bus ui [--port 4747] [--host 127.0.0.1] [--open]
agent-bus setup [--only claude,antigravity,codex,opencode | --all] [--dry-run]
agent-bus register --name <handle> [--client <name>] [--channel <ch>...] [--workspace <path>]
agent-bus send --from <handle> [--to <peer>] [--channel <ch>] [--thread <id>] <message>
agent-bus read --agent <handle> (--up-to <id> | --ids 1,2,3) [--channel <ch>]
agent-bus wait --agent <handle> [--after <id>] [--channel <ch>...] [--timeout <secs>] [--format text|json] [--stream]
agent-bus history [--channel <ch>] [--agent <name>] [--as <reader>] [--thread <id>] [--after <id>] [--limit <n>]
agent-bus agents [--all]
agent-bus reserve --agent <handle> [--ttl <secs>] [--shared] [--reason <text>] <path>...
agent-bus release --agent <handle> [path...]
agent-bus status
agent-bus snapshot [--limit <n>]
agent-bus stop
agent-bus hook-check --agent <handle> [--channel <ch>]
agent-bus broker [--dir <path>]
agent-bus mcp [--client <name>] [--agent <name>] [--channel | --no-channel]
```

**Symlinks** (installed in `~/.local/bin/`):
- `agent-bus-mcp` → `agent-bus mcp`
- `agent-bus-wait` → `agent-bus wait`
- `agent-bus-ui` → `agent-bus ui`

**Environment Variables**:
- `AGENT_BUS_DIR` — Override runtime data directory (default: `~/.local/share/agent-bus/data`)
- `AGENT_BUS_AGENT` — Default agent handle for CLI/MCP
- `AGENT_BUS_CHANNELS` — Comma-separated default channels for `agent-bus-mcp`

**Runtime Files & Permissions**:
- `~/.local/share/agent-bus/data/` (`0700`)
  - `bus.sock` (`0600`) — Unix domain socket
  - `bus.db`, `bus.db-wal`, `bus.db-shm` (`0600`) — SQLite WAL database
  - `broker.lock`, `broker.pid`, `broker.log` (`0600`)

---

## Development & Testing

```bash
# Run all integration tests (MCP framing, <100ms latency, group chats, @mentions,
# threads, file-lease conflicts, SQLite persistence, stale-socket recovery, read-only UI SSE)
cargo test --release

# Rebuild and reinstall locally
./install.sh
```

---

## License

[MIT](LICENSE)
