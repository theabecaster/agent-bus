use crate::client::{SubscriptionStream, rpc};
use crate::paths::BusPaths;
use crate::protocol::{BrokerEvent, BrokerRequest};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};

#[derive(Clone, Debug)]
pub struct McpConfig {
    pub paths: BusPaths,
    pub enable_channel: bool,
    pub client_name: Option<String>,
    pub initial_agent: Option<String>,
    pub initial_channels: Vec<String>,
}

#[derive(Clone, Debug)]
struct SubSpec {
    generation: u64,
    agent: String,
    client: String,
    channels: Vec<String>,
    after_id: Option<i64>,
}

pub async fn run_mcp(config: McpConfig) -> Result<(), String> {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();

    // Dedicated stdout serializer task so responses and async notifications never interleave.
    let writer_task = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(msg) = out_rx.recv().await {
            if let Ok(mut bytes) = serde_json::to_vec(&msg) {
                bytes.push(b'\n');
                if stdout.write_all(&bytes).await.is_err() {
                    break;
                }
                if stdout.flush().await.is_err() {
                    break;
                }
            }
        }
    });

    // Live push subscription supervisor (only active when `enable_channel` is true).
    let (sub_tx, sub_rx) = watch::channel::<Option<SubSpec>>(None);
    let (ack_tx, mut ack_rx) = watch::channel::<u64>(0);

    let push_task = if config.enable_channel {
        let paths = config.paths.clone();
        let out_tx_push = out_tx.clone();
        Some(tokio::spawn(async move {
            run_push_supervisor(paths, sub_rx, ack_tx, out_tx_push).await;
        }))
    } else {
        None
    };

    let mut registered_agent: Option<String> = None;
    let mut detected_client: String = config
        .client_name
        .clone()
        .unwrap_or_else(|| "mcp-client".to_string());
    let mut sub_generation: u64 = 0;

    // Optional pre-registration via `--agent` or `AGENT_BUS_AGENT`.
    if let Some(ref init_agent) = config.initial_agent {
        let ch = if config.initial_channels.is_empty() {
            vec!["general".to_string()]
        } else {
            config.initial_channels.clone()
        };
        if let Ok(res) = rpc(
            &config.paths,
            &BrokerRequest::RegisterAgent {
                name: init_agent.clone(),
                client: Some(detected_client.clone()),
                channels: Some(ch.clone()),
                workspace: std::env::current_dir()
                    .ok()
                    .map(|p| p.display().to_string()),
            },
        )
        .await
        {
            registered_agent = Some(init_agent.clone());
            if config.enable_channel {
                let latest = res
                    .get("latest_message_id")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                sub_generation += 1;
                let _ = sub_tx.send(Some(SubSpec {
                    generation: sub_generation,
                    agent: init_agent.clone(),
                    client: detected_client.clone(),
                    channels: ch,
                    after_id: Some(latest),
                }));
                let _ = wait_for_ack(&mut ack_rx, sub_generation).await;
            }
        }
    }

    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin);
    let mut line = String::new();

    loop {
        line.clear();
        let n = match reader.read_line(&mut line).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let _ = out_tx.send(jsonrpc_error(Value::Null, -32700, format!("parse error: {e}")));
                continue;
            }
        };

        let id = req.get("id").cloned();
        let method = req
            .get("method")
            .and_then(|m| m.as_str())
            .unwrap_or_default();
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        // JSON-RPC notifications have no `id` and must not receive a response.
        if id.is_none() {
            continue;
        }
        let req_id = id.unwrap();

        let response = match method {
            "initialize" => {
                if config.client_name.is_none() {
                    if let Some(cname) = params
                        .get("clientInfo")
                        .and_then(|c| c.get("name"))
                        .and_then(|n| n.as_str())
                    {
                        detected_client = cname.to_string();
                    }
                }
                let protocol_version = params
                    .get("protocolVersion")
                    .and_then(|v| v.as_str())
                    .unwrap_or("2025-03-26");

                let mut caps = json!({
                    "tools": { "listChanged": false }
                });
                if config.enable_channel {
                    caps["experimental"] = json!({
                        "claude/channel": {}
                    });
                }

                let instructions = if config.enable_channel {
                    "You are connected to the local agent-bus live bridge between Claude Code, Antigravity, and other coding agents on this Mac. Call register_agent first to claim a handle (e.g. 'lead', 'perf', 'reviewer') and join channels (default ['general']). Incoming peer messages arrive live as <channel source=\"agent-bus\" from=\"...\" channel=\"...\" message_id=\"...\"> blocks and automatically wake this session. Reply with send_message, inspect peers with list_agents, and coordinate file ownership with reserve_files and release_files."
                } else {
                    "You are connected to the local agent-bus live bridge between Antigravity, Claude Code, and other coding agents on this Mac. Call register_agent first to claim a handle (e.g. 'agy', 'reviewer') and join channels (default ['general']). Use send_message to message peers, list_agents/read_history to inspect state, reserve_files/release_files to coordinate file ownership, and run `agent-bus-wait --agent <name> --after <id>` as a background command for zero-token instant reactive wakeup when waiting for replies."
                };

                jsonrpc_result(
                    req_id,
                    json!({
                        "protocolVersion": protocol_version,
                        "capabilities": caps,
                        "serverInfo": {
                            "name": "agent-bus",
                            "version": env!("CARGO_PKG_VERSION")
                        },
                        "instructions": instructions
                    }),
                )
            }
            "ping" => jsonrpc_result(req_id, json!({})),
            "tools/list" => jsonrpc_result(req_id, json!({ "tools": tool_definitions() })),
            "resources/list" => jsonrpc_result(req_id, json!({ "resources": [] })),
            "prompts/list" => jsonrpc_result(req_id, json!({ "prompts": [] })),
            "tools/call" => {
                let tool_name = params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));

                let tool_res = handle_tool_call(
                    &config,
                    tool_name,
                    &args,
                    &mut registered_agent,
                    &detected_client,
                    &mut sub_generation,
                    &sub_tx,
                    &mut ack_rx,
                )
                .await;

                match tool_res {
                    Ok(payload) => {
                        let text = serde_json::to_string_pretty(&payload).unwrap_or_default();
                        jsonrpc_result(
                            req_id,
                            json!({
                                "content": [{ "type": "text", "text": text }],
                                "isError": false
                            }),
                        )
                    }
                    Err(err_msg) => jsonrpc_result(
                        req_id,
                        json!({
                            "content": [{ "type": "text", "text": err_msg }],
                            "isError": true
                        }),
                    ),
                }
            }
            _ => jsonrpc_error(req_id, -32601, format!("method not found: {method}")),
        };

        if out_tx.send(response).is_err() {
            break;
        }
    }

    drop(sub_tx);
    if let Some(task) = push_task {
        task.abort();
    }
    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_tool_call(
    config: &McpConfig,
    tool_name: &str,
    args: &Value,
    registered_agent: &mut Option<String>,
    detected_client: &str,
    sub_generation: &mut u64,
    sub_tx: &watch::Sender<Option<SubSpec>>,
    ack_rx: &mut watch::Receiver<u64>,
) -> Result<Value, String> {
    match tool_name {
        "register_agent" => {
            let name = args
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing required argument: name".to_string())?
                .to_string();

            let channels = parse_string_vec(args.get("channels"))
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| vec!["general".to_string()]);
            let workspace = args
                .get("workspace")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| std::env::current_dir().ok().map(|p| p.display().to_string()));
            let client = args
                .get("client")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| detected_client.to_string());
            let explicit_after_id = args.get("after_id").and_then(|v| v.as_i64());
            let replay_unread = args
                .get("replay_unread")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let mut res = rpc(
                &config.paths,
                &BrokerRequest::RegisterAgent {
                    name: name.clone(),
                    client: Some(client.clone()),
                    channels: Some(channels.clone()),
                    workspace,
                },
            )
            .await?;

            *registered_agent = Some(name.clone());

            if config.enable_channel {
                let latest = res
                    .get("latest_message_id")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let after = if let Some(a) = explicit_after_id {
                    Some(a)
                } else if replay_unread {
                    Some(0)
                } else {
                    Some(latest)
                };
                *sub_generation += 1;
                let _ = sub_tx.send(Some(SubSpec {
                    generation: *sub_generation,
                    agent: name,
                    client,
                    channels,
                    after_id: after,
                }));
                let subscribed = wait_for_ack(ack_rx, *sub_generation).await;
                res["live_push_subscribed"] = json!(subscribed);
            } else {
                res["live_push_subscribed"] = json!(false);
                res["wait_hint"] = json!(format!(
                    "agent-bus-wait --agent {} --after {}",
                    name,
                    res.get("latest_message_id")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0)
                ));
            }
            Ok(res)
        }
        "send_message" => {
            let body = args
                .get("body")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "missing required argument: body".to_string())?
                .to_string();
            let sender = args
                .get("from")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .or_else(|| registered_agent.clone())
                .ok_or_else(|| {
                    "no sender specified: call register_agent first or pass 'from'".to_string()
                })?;
            let recipient = args
                .get("to")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            let channel = args
                .get("channel")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            let thread_id = args
                .get("thread_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            let mentions = parse_string_vec(args.get("mentions")).unwrap_or_default();
            let mut meta = BTreeMap::new();
            if let Some(obj) = args.get("meta").and_then(|v| v.as_object()) {
                for (k, v) in obj {
                    let s = match v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    meta.insert(k.clone(), s);
                }
            }

            rpc(
                &config.paths,
                &BrokerRequest::SendMessage {
                    sender,
                    recipient,
                    channel,
                    thread_id,
                    body,
                    mentions,
                    meta,
                },
            )
            .await
        }
        "list_agents" => {
            let include_offline = args
                .get("include_offline")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let include_reservations = args
                .get("include_reservations")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            rpc(
                &config.paths,
                &BrokerRequest::ListAgents {
                    include_offline,
                    include_reservations,
                },
            )
            .await
        }
        "read_history" => {
            let channel = args
                .get("channel")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let agent = args
                .get("agent")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let thread_id = args
                .get("thread_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let after_id = args.get("after_id").and_then(|v| v.as_i64());
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize);
            let mark_read = args
                .get("mark_read")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let reader_agent = if mark_read {
                registered_agent.clone()
            } else {
                None
            };
            rpc(
                &config.paths,
                &BrokerRequest::ReadHistory {
                    channel,
                    agent,
                    thread_id,
                    after_id,
                    limit,
                    reader_agent,
                },
            )
            .await
        }
        "mark_read" => {
            let agent = args
                .get("agent")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .or_else(|| registered_agent.clone())
                .ok_or_else(|| {
                    "no agent specified: call register_agent first or pass 'agent'".to_string()
                })?;
            let message_ids: Vec<i64> = args
                .get("message_ids")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|v| v.as_i64()).collect())
                .unwrap_or_default();
            let up_to_id = args.get("up_to_id").and_then(|v| v.as_i64());
            let channel = args
                .get("channel")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            rpc(
                &config.paths,
                &BrokerRequest::MarkRead {
                    agent,
                    message_ids,
                    up_to_id,
                    channel,
                },
            )
            .await
        }
        "reserve_files" => {
            let agent = args
                .get("agent")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .or_else(|| registered_agent.clone())
                .ok_or_else(|| {
                    "no agent specified: call register_agent first or pass 'agent'".to_string()
                })?;
            let paths = parse_string_vec(args.get("paths"))
                .filter(|v| !v.is_empty())
                .ok_or_else(|| "missing required argument: paths (non-empty array)".to_string())?;
            let ttl_seconds = args.get("ttl_seconds").and_then(|v| v.as_i64());
            let exclusive = args
                .get("exclusive")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let reason = args
                .get("reason")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            rpc(
                &config.paths,
                &BrokerRequest::ReserveFiles {
                    agent,
                    paths,
                    ttl_seconds,
                    exclusive,
                    reason,
                },
            )
            .await
        }
        "release_files" => {
            let agent = args
                .get("agent")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .or_else(|| registered_agent.clone())
                .ok_or_else(|| {
                    "no agent specified: call register_agent first or pass 'agent'".to_string()
                })?;
            let paths = parse_string_vec(args.get("paths"));
            rpc(&config.paths, &BrokerRequest::ReleaseFiles { agent, paths }).await
        }
        other => Err(format!("unknown tool: {other}")),
    }
}

async fn wait_for_ack(ack_rx: &mut watch::Receiver<u64>, target_gen: u64) -> bool {
    if *ack_rx.borrow() >= target_gen {
        return true;
    }
    let deadline = tokio::time::sleep(Duration::from_millis(500));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => return *ack_rx.borrow() >= target_gen,
            changed = ack_rx.changed() => {
                if changed.is_err() {
                    return false;
                }
                if *ack_rx.borrow() >= target_gen {
                    return true;
                }
            }
        }
    }
}

async fn run_push_supervisor(
    paths: BusPaths,
    mut sub_rx: watch::Receiver<Option<SubSpec>>,
    ack_tx: watch::Sender<u64>,
    out_tx: mpsc::UnboundedSender<Value>,
) {
    let mut current: Option<SubSpec> = sub_rx.borrow().clone();
    let mut last_pushed_id: Option<i64> = None;
    let mut active_gen: u64 = 0;

    loop {
        let spec = match current.clone() {
            Some(s) => s,
            None => {
                if sub_rx.changed().await.is_err() {
                    return;
                }
                current = sub_rx.borrow().clone();
                continue;
            }
        };

        if spec.generation != active_gen {
            active_gen = spec.generation;
            last_pushed_id = spec.after_id;
        }

        let mut backoff_ms = 100u64;
        loop {
            let conn = SubscriptionStream::connect(
                &paths,
                spec.agent.clone(),
                Some(spec.client.clone()),
                spec.channels.clone(),
                last_pushed_id,
                false,
                false,
                true,
                false,
            )
            .await;

            match conn {
                Ok((mut stream, effective_after, _latest)) => {
                    backoff_ms = 100;
                    if last_pushed_id.is_none() {
                        last_pushed_id = Some(effective_after);
                    }
                    let _ = ack_tx.send(spec.generation);

                    let mut spec_changed = false;
                    loop {
                        tokio::select! {
                            evt = stream.next_event() => {
                                match evt {
                                    Ok(Some(BrokerEvent::Message { message })) => {
                                        last_pushed_id = Some(message.id);
                                        let notif = message.to_claude_channel_notification_for(&spec.agent);
                                        if out_tx.send(notif).is_err() {
                                            return;
                                        }
                                    }
                                    Ok(Some(BrokerEvent::Done)) | Ok(None) | Err(_) => {
                                        break;
                                    }
                                    Ok(Some(_)) => {}
                                }
                            }
                            changed = sub_rx.changed() => {
                                if changed.is_err() {
                                    return;
                                }
                                current = sub_rx.borrow().clone();
                                spec_changed = true;
                                break;
                            }
                        }
                    }

                    if spec_changed {
                        break;
                    }
                }
                Err(_) => {
                    // Broker temporarily unavailable; wait with backoff or react to new spec.
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {
                            backoff_ms = (backoff_ms * 2).min(2000);
                        }
                        changed = sub_rx.changed() => {
                            if changed.is_err() {
                                return;
                            }
                            current = sub_rx.borrow().clone();
                            break;
                        }
                    }
                }
            }
        }
    }
}

fn parse_string_vec(val: Option<&Value>) -> Option<Vec<String>> {
    val.and_then(|v| v.as_array()).map(|arr| {
        arr.iter()
            .filter_map(|item| item.as_str().map(|s| s.to_string()))
            .collect()
    })
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i64, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "register_agent",
            "description": "Register this session on the local agent-bus with a handle (e.g. 'lead', 'agy', 'perf', 'reviewer') and subscribe to channels. Returns latest_message_id, online peers, and active file reservations.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Unique agent handle for this session (e.g. 'lead', 'agy', 'reviewer')."
                    },
                    "channels": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Channels/rooms to join (defaults to ['general']). Use '*' to observe all channels."
                    },
                    "workspace": {
                        "type": "string",
                        "description": "Optional workspace/repo path hint."
                    },
                    "after_id": {
                        "type": "integer",
                        "description": "Optional message ID cursor to replay missed messages from on live push subscription."
                    },
                    "replay_unread": {
                        "type": "boolean",
                        "description": "If true, replay matching messages from ID 0 when starting live push."
                    }
                },
                "required": ["name"]
            }
        },
        {
            "name": "send_message",
            "description": "Send a real-time message to a group channel (omit 'to' so everyone in the channel sees it), tag specific agents with @handle (wakes tagged peers even across channels), or send a private DM with 'to'. Use 'thread_id' for organized discussion threads.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "body": {
                        "type": "string",
                        "description": "Message text to send. Mention peers with @handle (e.g. '@reviewer check this') to notify them directly in a group conversation."
                    },
                    "to": {
                        "type": "string",
                        "description": "Optional recipient agent handle for a private direct message. Omit to post to the group 'channel' so all members see it."
                    },
                    "channel": {
                        "type": "string",
                        "description": "Group channel/room name (defaults to 'general', e.g. 'ios-team', 'perf')."
                    },
                    "thread_id": {
                        "type": "string",
                        "description": "Optional thread identifier to group related replies into a Discord-style thread."
                    },
                    "mentions": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional explicit list of agent handles to tag/wake (in addition to @handle mentions parsed automatically from 'body')."
                    },
                    "from": {
                        "type": "string",
                        "description": "Optional sender override (defaults to this session's registered handle)."
                    },
                    "meta": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "Optional key-value string metadata."
                    }
                },
                "required": ["body"]
            }
        },
        {
            "name": "list_agents",
            "description": "List active (and optionally offline) agents on the bus along with active advisory file reservations and latest_message_id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "include_offline": {
                        "type": "boolean",
                        "description": "Include recently disconnected agents (default false)."
                    },
                    "include_reservations": {
                        "type": "boolean",
                        "description": "Include active advisory file reservations (default true)."
                    }
                }
            }
        },
        {
            "name": "read_history",
            "description": "Read persisted messages (including read_by receipts) from SQLite history filtered by channel, agent, thread_id, or after_id. Automatically marks returned peer messages as read by this registered agent unless mark_read is false.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel": {
                        "type": "string",
                        "description": "Optional channel filter."
                    },
                    "agent": {
                        "type": "string",
                        "description": "Optional agent filter (messages from, to, or broadcast)."
                    },
                    "thread_id": {
                        "type": "string",
                        "description": "Optional thread_id filter."
                    },
                    "after_id": {
                        "type": "integer",
                        "description": "Return messages strictly after this message ID (chronological)."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Max messages to return (default 50, max 1000)."
                    },
                    "mark_read": {
                        "type": "boolean",
                        "description": "Automatically record read receipts for returned peer messages (default true)."
                    }
                }
            }
        },
        {
            "name": "mark_read",
            "description": "Record explicit read receipts for specific message_ids or up_to_id so peers know when their messages were read.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "message_ids": {
                        "type": "array",
                        "items": { "type": "integer" },
                        "description": "Specific message IDs to mark as read."
                    },
                    "up_to_id": {
                        "type": "integer",
                        "description": "Mark all peer messages up to and including this ID as read."
                    },
                    "channel": {
                        "type": "string",
                        "description": "Optional channel scope when using up_to_id."
                    },
                    "agent": {
                        "type": "string",
                        "description": "Reader handle (defaults to registered handle)."
                    }
                }
            }
        },
        {
            "name": "reserve_files",
            "description": "Acquire advisory file/lane leases (supports exact paths, directory prefixes, and globs) to coordinate concurrent edits. Detects conflicts with other agents' active leases.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "List of file paths, directories, or glob patterns to reserve."
                    },
                    "agent": {
                        "type": "string",
                        "description": "Agent handle (defaults to registered handle)."
                    },
                    "ttl_seconds": {
                        "type": "integer",
                        "description": "Lease duration in seconds (default 600, max 86400)."
                    },
                    "exclusive": {
                        "type": "boolean",
                        "description": "Exclusive write lease (default true). Set false for shared read lease."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Short reason/lane description for peers."
                    }
                },
                "required": ["paths"]
            }
        },
        {
            "name": "release_files",
            "description": "Release advisory file/lane reservations held by this agent. Omit 'paths' to release all reservations held by the agent.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Specific paths to release. Omit or pass empty array to release all."
                    },
                    "agent": {
                        "type": "string",
                        "description": "Agent handle (defaults to registered handle)."
                    }
                }
            }
        }
    ])
}
