use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempBus {
    dir: PathBuf,
}

impl TempBus {
    fn new(label: &str) -> Self {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ab-{}-{}-{}",
            std::process::id(),
            n,
            label
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp bus dir");
        Self { dir }
    }

    fn bin() -> &'static str {
        env!("CARGO_BIN_EXE_agent-bus")
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(Self::bin());
        c.args(args).env("AGENT_BUS_DIR", &self.dir);
        c
    }

    fn stop_broker(&self) {
        let _ = self.cmd(&["stop"]).output();
        let sock = self.dir.join("bus.sock");
        for _ in 0..40 {
            if !sock.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for TempBus {
    fn drop(&mut self) {
        self.stop_broker();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct McpHarness {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpHarness {
    fn spawn(bus_dir: &Path, extra_args: &[&str]) -> Self {
        let mut cmd = Command::new(TempBus::bin());
        cmd.arg("mcp")
            .arg("--dir")
            .arg(bus_dir)
            .args(extra_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn mcp server");
        let stdin = child.stdin.take().expect("mcp stdin");
        let stdout = BufReader::new(child.stdout.take().expect("mcp stdout"));
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn send_raw(&mut self, msg: &Value) {
        let line = serde_json::to_string(msg).expect("encode jsonrpc");
        writeln!(self.stdin, "{line}").expect("write mcp stdin");
        self.stdin.flush().expect("flush mcp stdin");
    }

    fn read_json(&mut self) -> Value {
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).expect("read mcp stdout");
        assert!(n > 0, "unexpected EOF from mcp server");
        serde_json::from_str(line.trim()).expect("parse jsonrpc line")
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send_raw(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }));
        loop {
            let msg = self.read_json();
            if msg.get("id").and_then(|v| v.as_u64()) == Some(id) {
                return msg;
            }
        }
    }

    fn initialize(&mut self) -> Value {
        let resp = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "claude-code", "version": "2.1.347" }
            }),
        );
        self.send_raw(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }));
        resp
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let resp = self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments
            }),
        );
        let text = resp["result"]["content"][0]["text"]
            .as_str()
            .expect("tool text payload");
        serde_json::from_str(text).expect("tool json payload")
    }
}

impl Drop for McpHarness {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn test_mcp_initialize_tools_and_claude_channel_framing() {
    let bus = TempBus::new("mcp");
    let mut mcp = McpHarness::spawn(&bus.dir, &[]);

    let init = mcp.initialize();
    assert_eq!(init["result"]["serverInfo"]["name"], "agent-bus");
    assert!(
        init["result"]["capabilities"]["experimental"]["claude/channel"].is_object(),
        "must declare experimental claude/channel capability: {init}"
    );
    assert!(
        init["result"]["instructions"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );

    let tools_resp = mcp.request("tools/list", json!({}));
    let names: Vec<&str> = tools_resp["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for required in [
        "register_agent",
        "send_message",
        "list_agents",
        "read_history",
        "reserve_files",
        "release_files",
    ] {
        assert!(
            names.contains(&required),
            "missing required tool {required} in {names:?}"
        );
    }

    let reg = mcp.call_tool("register_agent", json!({ "name": "lead" }));
    assert_eq!(reg["live_push_subscribed"], true);

    // Push a message with custom meta including hyphens (must be sanitized to `[a-zA-Z0-9_]`).
    let mut sender = McpHarness::spawn(&bus.dir, &["--no-channel", "--client", "antigravity"]);
    sender.initialize();
    sender.call_tool("register_agent", json!({ "name": "agy" }));

    let t0 = Instant::now();
    let sent = sender.call_tool(
        "send_message",
        json!({
            "to": "lead",
            "thread_id": "t-42",
            "body": "perf benchmark passed",
            "meta": { "build-id": "991", "severity": "info" }
        }),
    );
    assert_eq!(sent["delivered_to"], 1);

    let notif = mcp.read_json();
    let latency = t0.elapsed();
    assert!(
        latency < Duration::from_millis(100),
        "push wakeup latency too high: {latency:?}"
    );
    assert_eq!(notif["jsonrpc"], "2.0");
    assert_eq!(notif["method"], "notifications/claude/channel");
    assert_eq!(notif["params"]["content"], "perf benchmark passed");
    let meta = notif["params"]["meta"].as_object().expect("meta object");
    assert_eq!(meta["from"], "agy");
    assert_eq!(meta["to"], "lead");
    assert_eq!(meta["channel"], "general");
    assert_eq!(meta["thread_id"], "t-42");
    assert_eq!(meta["build_id"], "991");
    assert_eq!(meta["severity"], "info");
    assert!(meta.contains_key("message_id"));
    assert!(meta.contains_key("timestamp"));
    for (k, v) in meta {
        assert!(
            k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "invalid meta key for Claude Code <channel>: {k}"
        );
        assert!(v.is_string(), "meta value must be string for key {k}: {v}");
    }
}

#[test]
fn test_concurrent_two_way_delivery_and_latency() {
    let bus = TempBus::new("twoway");
    let mut a = McpHarness::spawn(&bus.dir, &[]);
    let mut b = McpHarness::spawn(&bus.dir, &[]);
    a.initialize();
    b.initialize();
    assert_eq!(
        a.call_tool("register_agent", json!({ "name": "lead" }))["live_push_subscribed"],
        true
    );
    assert_eq!(
        b.call_tool("register_agent", json!({ "name": "reviewer" }))["live_push_subscribed"],
        true
    );

    let mut max_latency = Duration::ZERO;
    for i in 0..10 {
        let t0 = Instant::now();
        a.call_tool(
            "send_message",
            json!({ "to": "reviewer", "body": format!("req-{i}") }),
        );
        let n_b = b.read_json();
        let d1 = t0.elapsed();
        assert_eq!(n_b["params"]["content"], format!("req-{i}"));

        let t1 = Instant::now();
        b.call_tool(
            "send_message",
            json!({ "to": "lead", "body": format!("ack-{i}") }),
        );
        let n_a = a.read_json();
        let d2 = t1.elapsed();
        assert_eq!(n_a["params"]["content"], format!("ack-{i}"));

        max_latency = max_latency.max(d1).max(d2);
    }
    assert!(
        max_latency < Duration::from_millis(100),
        "max two-way wakeup latency exceeded 100ms: {max_latency:?}"
    );
}

#[test]
fn test_waiter_e2e_wakes_immediately_from_mcp_send() {
    let bus = TempBus::new("waiter");

    // Start MCP server first so broker is up and baseline message id is 0.
    let mut mcp = McpHarness::spawn(&bus.dir, &[]);
    mcp.initialize();
    mcp.call_tool("register_agent", json!({ "name": "lead" }));

    // Launch `agent-bus wait` blocking on Unix socket.
    let waiter = bus
        .cmd(&[
            "wait",
            "--agent",
            "agy",
            "--after",
            "0",
            "--timeout",
            "5",
            "--format",
            "json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn waiter");

    // Give waiter a brief moment to register its subscription on the broker.
    std::thread::sleep(Duration::from_millis(40));

    let t0 = Instant::now();
    let sent = mcp.call_tool(
        "send_message",
        json!({ "to": "agy", "body": "wake up agy immediately" }),
    );
    let output = waiter.wait_with_output().expect("wait for waiter");
    let wakeup_elapsed = t0.elapsed();

    assert!(
        output.status.success(),
        "waiter failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        wakeup_elapsed < Duration::from_millis(100),
        "waiter wakeup took too long: {wakeup_elapsed:?}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: Value = serde_json::from_str(stdout.trim()).expect("waiter json output");
    assert_eq!(parsed["body"], "wake up agy immediately");
    assert_eq!(parsed["sender"], "lead");
    assert_eq!(parsed["recipient"], "agy");
    assert_eq!(parsed["id"], sent["message"]["id"]);
}

#[test]
fn test_sqlite_persistence_across_broker_restart() {
    let bus = TempBus::new("persist");

    let send_out = bus
        .cmd(&["send", "--from", "lead", "--to", "agy", "persisted payload"])
        .output()
        .expect("send message");
    assert!(send_out.status.success());

    let res_out = bus
        .cmd(&[
            "reserve",
            "--agent",
            "lead",
            "--ttl",
            "600",
            "--reason",
            "perf work",
            "Packages/PlainKit/TabStore.swift",
        ])
        .output()
        .expect("reserve file");
    assert!(res_out.status.success());

    // Stop the broker completely and confirm it's down.
    bus.stop_broker();
    assert!(!bus.dir.join("bus.sock").exists());

    // Querying history auto-starts a fresh broker backed by the same SQLite WAL DB.
    let hist_out = bus.cmd(&["history"]).output().expect("read history");
    assert!(hist_out.status.success());
    let hist: Value = serde_json::from_slice(&hist_out.stdout).expect("parse history");
    let msgs = hist["messages"].as_array().expect("messages array");
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["body"], "persisted payload");

    // Reservation must also persist across restart.
    let conflict_out = bus
        .cmd(&[
            "reserve",
            "--agent",
            "perf",
            "Packages/PlainKit/TabStore.swift",
        ])
        .output()
        .expect("conflict check after restart");
    assert!(!conflict_out.status.success());
    let conflict_json: Value = serde_json::from_slice(&conflict_out.stdout).expect("conflict json");
    assert_eq!(conflict_json["granted"], false);
    assert_eq!(conflict_json["conflicts"][0]["existing"]["agent"], "lead");
}

#[test]
fn test_stale_socket_recovery_and_0600_permissions() {
    let bus = TempBus::new("stale");
    let sock_path = bus.dir.join("bus.sock");

    // Create a genuine dead Unix socket file (bind then drop listener without unlinking).
    {
        let listener = UnixListener::bind(&sock_path).expect("create stale socket");
        drop(listener);
    }
    assert!(sock_path.exists());

    // Auto-start must detect dead socket, acquire flock, unlink stale socket, and recover.
    let out = bus
        .cmd(&["send", "--from", "lead", "after stale recovery"])
        .output()
        .expect("send after stale socket");
    assert!(
        out.status.success(),
        "stale socket recovery failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let dir_mode = fs::metadata(&bus.dir).unwrap().permissions().mode() & 0o777;
    let sock_mode = fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
    let db_mode = fs::metadata(bus.dir.join("bus.db"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700, "data dir must be 0700, got {:o}", dir_mode);
    assert_eq!(sock_mode, 0o600, "socket must be 0600, got {:o}", sock_mode);
    assert_eq!(db_mode, 0o600, "db must be 0600, got {:o}", db_mode);
}

#[test]
fn test_advisory_file_lease_conflicts_and_release() {
    let bus = TempBus::new("leases");
    let mut mcp = McpHarness::spawn(&bus.dir, &["--no-channel"]);
    mcp.initialize();

    // Exclusive directory reservation by `lead`.
    let r1 = mcp.call_tool(
        "reserve_files",
        json!({
            "agent": "lead",
            "paths": ["Packages/PlainKit/Sources"],
            "reason": "tab refactor"
        }),
    );
    assert_eq!(r1["granted"], true);

    // Overlapping child file by `perf` -> conflict.
    let r2 = mcp.call_tool(
        "reserve_files",
        json!({
            "agent": "perf",
            "paths": ["Packages/PlainKit/Sources/TabStore.swift"]
        }),
    );
    assert_eq!(r2["granted"], false);
    assert_eq!(r2["conflicts"][0]["existing"]["agent"], "lead");

    // Overlapping glob by `perf` -> conflict.
    let r3 = mcp.call_tool(
        "reserve_files",
        json!({
            "agent": "perf",
            "paths": ["Packages/PlainKit/Sources/*.swift"]
        }),
    );
    assert_eq!(r3["granted"], false);

    // Unrelated path -> granted.
    let r4 = mcp.call_tool(
        "reserve_files",
        json!({
            "agent": "perf",
            "paths": ["server/main.go"]
        }),
    );
    assert_eq!(r4["granted"], true);

    // Shared read leases don't conflict with each other, but block exclusive write leases.
    let s1 = mcp.call_tool(
        "reserve_files",
        json!({
            "agent": "lead",
            "paths": ["docs/architecture.md"],
            "exclusive": false
        }),
    );
    assert_eq!(s1["granted"], true);
    let s2 = mcp.call_tool(
        "reserve_files",
        json!({
            "agent": "perf",
            "paths": ["docs/architecture.md"],
            "exclusive": false
        }),
    );
    assert_eq!(s2["granted"], true);
    let s3 = mcp.call_tool(
        "reserve_files",
        json!({
            "agent": "reviewer",
            "paths": ["docs/architecture.md"],
            "exclusive": true
        }),
    );
    assert_eq!(s3["granted"], false);

    // Release lead's directory lease -> perf can now reserve the child file.
    let rel = mcp.call_tool(
        "release_files",
        json!({
            "agent": "lead",
            "paths": ["Packages/PlainKit/Sources"]
        }),
    );
    assert_eq!(rel["released_count"], 1);

    let r5 = mcp.call_tool(
        "reserve_files",
        json!({
            "agent": "perf",
            "paths": ["Packages/PlainKit/Sources/TabStore.swift"]
        }),
    );
    assert_eq!(r5["granted"], true);
}

#[test]
fn test_group_chat_mentions_and_threads() {
    let bus = TempBus::new("groups");
    let mut lead = McpHarness::spawn(&bus.dir, &[]);
    let mut perf = McpHarness::spawn(&bus.dir, &[]);
    let mut reviewer = McpHarness::spawn(&bus.dir, &[]);
    lead.initialize();
    perf.initialize();
    reviewer.initialize();

    // `lead` and `perf` join #ios-team; `reviewer` is only in #general.
    assert_eq!(
        lead.call_tool(
            "register_agent",
            json!({ "name": "lead", "channels": ["general", "ios-team"] })
        )["live_push_subscribed"],
        true
    );
    assert_eq!(
        perf.call_tool(
            "register_agent",
            json!({ "name": "perf", "channels": ["general", "ios-team"] })
        )["live_push_subscribed"],
        true
    );
    assert_eq!(
        reviewer.call_tool(
            "register_agent",
            json!({ "name": "reviewer", "channels": ["general"] })
        )["live_push_subscribed"],
        true
    );

    // Group message in #ios-team tagging @reviewer (who isn't in #ios-team yet) + email that must NOT be parsed as mention.
    let sent = lead.call_tool(
        "send_message",
        json!({
            "channel": "ios-team",
            "thread_id": "scroll-jank",
            "body": "Hey @reviewer please check scroll bench with @perf (ignore foo@example.com)"
        }),
    );
    assert_eq!(sent["delivered_to"], 2);
    let mentions: Vec<&str> = sent["message"]["mentions"]
        .as_array()
        .expect("mentions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(mentions, vec!["reviewer", "perf"]);

    // Both `perf` (member of #ios-team) AND `reviewer` (tagged via @reviewer) receive live push!
    let n_perf = perf.read_json();
    assert_eq!(n_perf["params"]["meta"]["channel"], "ios-team");
    assert_eq!(n_perf["params"]["meta"]["thread_id"], "scroll-jank");
    assert_eq!(n_perf["params"]["meta"]["mentioned"], "true");

    let n_rev = reviewer.read_json();
    assert_eq!(n_rev["params"]["meta"]["channel"], "ios-team");
    assert_eq!(n_rev["params"]["meta"]["mentioned"], "true");
    assert_eq!(n_rev["params"]["meta"]["mentions"], "reviewer,perf");
}

#[test]
fn test_ui_read_only_sse_and_independent_lifecycle() {
    use std::io::Read;
    use std::net::{TcpListener, TcpStream};

    let bus = TempBus::new("ui");
    // Reserve an ephemeral localhost port for the test UI server.
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        l.local_addr().unwrap().port()
    };

    // Seed one message before starting UI.
    assert!(
        bus.cmd(&[
            "send",
            "--from",
            "lead",
            "--channel",
            "team",
            "--thread",
            "t1",
            "hello @perf"
        ])
        .output()
        .unwrap()
        .status
        .success()
    );

    // Start separate UI observer process.
    let mut ui_proc = bus
        .cmd(&["ui", "--port", &port.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ui process");

    // Wait for TCP port to accept connections.
    let addr = format!("127.0.0.1:{port}");
    let mut connected = false;
    for _ in 0..40 {
        if TcpStream::connect(&addr).is_ok() {
            connected = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(connected, "UI server did not bind on {addr}");

    // 1. GET / returns HTML observer page.
    {
        let mut s = TcpStream::connect(&addr).unwrap();
        s.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert!(resp.contains("Read-only"));
    }

    // 2. POST /api/snapshot is strictly rejected (405 Method Not Allowed — read-only!).
    {
        let mut s = TcpStream::connect(&addr).unwrap();
        s.write_all(b"POST /api/snapshot HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 405"),
            "UI must reject POST, got: {resp}"
        );
    }

    // 2b. POST /api/broker/stop without CSRF token is rejected (403 Forbidden!).
    {
        let mut s = TcpStream::connect(&addr).unwrap();
        s.write_all(
            b"POST /api/broker/stop HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        )
        .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 403"),
            "Control endpoint must require CSRF token, got: {resp}"
        );
    }

    // 3. GET /api/snapshot returns persisted message + channels.
    {
        let mut s = TcpStream::connect(&addr).unwrap();
        s.write_all(b"GET /api/snapshot HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        let body = resp.split("\r\n\r\n").nth(1).expect("http body");
        let snap: Value = serde_json::from_str(body).expect("snapshot json");
        assert_eq!(snap["messages"][0]["body"], "hello @perf");
        assert_eq!(snap["messages"][0]["thread_id"], "t1");
    }

    // 4. SSE /api/events pushes new messages live in real time.
    {
        let mut s = TcpStream::connect(&addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.write_all(b"GET /api/events HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut reader = BufReader::new(s);

        // Read headers + initial snapshot event.
        let mut saw_snapshot = false;
        let mut line = String::new();
        for _ in 0..30 {
            line.clear();
            let n = reader.read_line(&mut line).unwrap();
            assert!(n > 0);
            if line.trim() == "event: snapshot" {
                saw_snapshot = true;
                break;
            }
        }
        assert!(saw_snapshot, "SSE must emit initial snapshot");

        // Send a brand new message and confirm SSE delivers `event: message`.
        assert!(
            bus.cmd(&["send", "--from", "perf", "--channel", "team", "sse live ping"])
                .output()
                .unwrap()
                .status
                .success()
        );
        let mut saw_live_msg = false;
        for _ in 0..30 {
            line.clear();
            let n = reader.read_line(&mut line).unwrap();
            assert!(n > 0);
            if line.contains("sse live ping") {
                saw_live_msg = true;
                break;
            }
        }
        assert!(saw_live_msg, "SSE must push live message");
    }

    // 5. Stop UI process -> broker MUST remain running and healthy!
    let _ = ui_proc.kill();
    let _ = ui_proc.wait();
    let status_out = bus.cmd(&["status"]).output().unwrap();
    assert!(
        status_out.status.success(),
        "closing UI must NOT stop the broker"
    );
}

#[test]
fn test_read_receipts_auto_and_explicit() {
    let bus = TempBus::new("receipts");
    let mut lead = McpHarness::spawn(&bus.dir, &[]);
    let mut agy = McpHarness::spawn(&bus.dir, &["--no-channel"]);
    lead.initialize();
    agy.initialize();

    lead.call_tool("register_agent", json!({ "name": "lead" }));
    agy.call_tool("register_agent", json!({ "name": "agy" }));

    // Lead sends a message; initially unread.
    let sent = lead.call_tool(
        "send_message",
        json!({ "channel": "general", "body": "please confirm receipt" }),
    );
    let msg_id = sent["message"]["id"].as_i64().unwrap();

    let h0 = lead.call_tool("read_history", json!({ "mark_read": false }));
    assert!(
        h0["messages"][0].get("read_by").is_none(),
        "message should start unread: {h0}"
    );

    // When `agy` reads history, receipt is recorded automatically!
    let h_agy = agy.call_tool("read_history", json!({ "channel": "general" }));
    let rb = h_agy["messages"][0]["read_by"].as_array().expect("read_by array");
    assert_eq!(rb.len(), 1);
    assert_eq!(rb[0]["agent"], "agy");
    assert!(rb[0]["read_at_ms"].as_i64().unwrap() > 0);

    // Explicit `mark_read` by a third agent (`reviewer`) appends cleanly.
    let mut reviewer = McpHarness::spawn(&bus.dir, &["--no-channel"]);
    reviewer.initialize();
    reviewer.call_tool("register_agent", json!({ "name": "reviewer" }));
    let mr = reviewer.call_tool("mark_read", json!({ "message_ids": [msg_id] }));
    assert_eq!(mr["marked_ids"], json!([msg_id]));

    // `lead` checks history and sees BOTH receipts (`agy` and `reviewer`) with timestamps.
    let h_lead = lead.call_tool("read_history", json!({ "mark_read": false }));
    let readers: Vec<&str> = h_lead["messages"][0]["read_by"]
        .as_array()
        .expect("read_by array")
        .iter()
        .filter_map(|r| r["agent"].as_str())
        .collect();
    assert_eq!(readers, vec!["agy", "reviewer"]);
}
