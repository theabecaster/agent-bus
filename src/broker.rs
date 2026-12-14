use crate::db::Store;
use crate::paths::{BusPaths, FlockGuard, chmod_0600, set_private_umask};
use crate::protocol::{BrokerEvent, BrokerRequest, BrokerResponse, Message, StatusInfo};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{RwLock, mpsc, watch};

enum SubDelivery {
    Message(Arc<Message>),
    ReadReceipt {
        message_ids: Vec<i64>,
        agent: String,
        read_at_ms: i64,
    },
    StateChanged(String),
}

struct Subscriber {
    agent: String,
    channels: Vec<String>,
    include_self: bool,
    watch_state: bool,
    tx: mpsc::UnboundedSender<SubDelivery>,
}

struct BrokerState {
    paths: BusPaths,
    store: Mutex<Store>,
    subscribers: RwLock<HashMap<u64, Subscriber>>,
    next_sub_id: AtomicU64,
    shutdown_tx: watch::Sender<bool>,
}

impl BrokerState {
    async fn fanout(&self, msg: Arc<Message>) -> usize {
        let subs = self.subscribers.read().await;
        let mut delivered = 0usize;
        for sub in subs.values() {
            if msg.matches_subscriber(&sub.agent, &sub.channels, sub.include_self)
                && sub.tx.send(SubDelivery::Message(Arc::clone(&msg))).is_ok()
            {
                delivered += 1;
            }
        }
        delivered
    }

    async fn notify_state_changed(&self, reason: &str) {
        let subs = self.subscribers.read().await;
        for sub in subs.values() {
            if sub.watch_state {
                let _ = sub.tx.send(SubDelivery::StateChanged(reason.to_string()));
            }
        }
    }

    async fn notify_read_receipt(&self, message_ids: Vec<i64>, agent: &str, read_at_ms: i64) {
        if message_ids.is_empty() {
            return;
        }
        let subs = self.subscribers.read().await;
        for sub in subs.values() {
            if sub.watch_state {
                let _ = sub.tx.send(SubDelivery::ReadReceipt {
                    message_ids: message_ids.clone(),
                    agent: agent.to_string(),
                    read_at_ms,
                });
            }
        }
    }
}

pub async fn run_broker(paths: BusPaths) -> Result<(), String> {
    set_private_umask();
    paths
        .ensure_dir()
        .map_err(|e| format!("create data dir: {e}"))?;

    let _lock = match FlockGuard::try_acquire(&paths.lock_path())
        .map_err(|e| format!("acquire broker lock: {e}"))?
    {
        Some(guard) => guard,
        None => {
            // Another broker already holds the exclusive flock.
            return Ok(());
        }
    };

    let sock_path = paths.socket_path();
    if sock_path.exists() {
        let _ = fs::remove_file(&sock_path);
    }

    let store = Store::open(&paths.db_path())?;
    let listener = UnixListener::bind(&sock_path)
        .map_err(|e| format!("bind unix socket {}: {e}", sock_path.display()))?;
    chmod_0600(&sock_path).map_err(|e| format!("chmod socket 0600: {e}"))?;

    // Write informational PID file (0600).
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(paths.pid_path())
    {
        let _ = writeln!(f, "{}", std::process::id());
    }
    let _ = chmod_0600(&paths.pid_path());

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let state = Arc::new(BrokerState {
        paths: paths.clone(),
        store: Mutex::new(store),
        subscribers: RwLock::new(HashMap::new()),
        next_sub_id: AtomicU64::new(1),
        shutdown_tx,
    });

    // Signal handler task (SIGINT + SIGTERM).
    let sig_tx = state.shutdown_tx.clone();
    tokio::spawn(async move {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        let ctrl_c = tokio::signal::ctrl_c();
        match sigterm.as_mut() {
            Some(term) => {
                tokio::select! {
                    _ = ctrl_c => {}
                    _ = term.recv() => {}
                }
            }
            None => {
                let _ = ctrl_c.await;
            }
        }
        let _ = sig_tx.send(true);
    });

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _)) => {
                        let st = Arc::clone(&state);
                        let rx = shutdown_rx.clone();
                        tokio::spawn(async move {
                            handle_connection(st, stream, rx).await;
                        });
                    }
                    Err(e) => {
                        eprintln!("agent-bus broker accept error: {e}");
                    }
                }
            }
        }
    }

    let _ = fs::remove_file(&sock_path);
    let _ = fs::remove_file(paths.pid_path());
    Ok(())
}

async fn handle_connection(
    state: Arc<BrokerState>,
    stream: UnixStream,
    shutdown_rx: watch::Receiver<bool>,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    loop {
        line.clear();
        let n = match reader.read_line(&mut line).await {
            Ok(0) => return,
            Ok(n) => n,
            Err(_) => return,
        };
        if n == 0 {
            return;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: BrokerRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                let _ = write_json_line(&mut write_half, &BrokerResponse::err(format!("invalid request: {e}"))).await;
                continue;
            }
        };

        if let BrokerRequest::Subscribe {
            agent,
            client,
            channels,
            after_id,
            one_shot,
            include_self,
            track_presence,
            watch_state,
        } = req
        {
            handle_subscribe(
                state,
                reader,
                write_half,
                shutdown_rx,
                agent,
                client,
                channels,
                after_id,
                one_shot,
                include_self,
                track_presence,
                watch_state,
            )
            .await;
            return;
        }

        let resp = handle_rpc(&state, req).await;
        if write_json_line(&mut write_half, &resp).await.is_err() {
            return;
        }
    }
}

async fn handle_rpc(state: &Arc<BrokerState>, req: BrokerRequest) -> BrokerResponse {
    match req {
        BrokerRequest::Ping => BrokerResponse::ok(serde_json::json!({ "pong": true })),
        BrokerRequest::Stop => {
            let _ = state.shutdown_tx.send(true);
            BrokerResponse::ok(serde_json::json!({ "stopping": true }))
        }
        BrokerRequest::Status => {
            let live_subscribers = state.subscribers.read().await.len();
            let guard = match state.store.lock() {
                Ok(g) => g,
                Err(_) => return BrokerResponse::err("store mutex poisoned"),
            };
            let mut store = guard;
            let all_agents = match store.list_agents(true) {
                Ok(a) => a,
                Err(e) => return BrokerResponse::err(e),
            };
            let online_agents = all_agents.iter().filter(|a| a.status == "online").count();
            let total_messages = store.total_messages().unwrap_or(0);
            let latest_message_id = store.latest_message_id().unwrap_or(0);
            let active_reservations = store.list_reservations().map(|r| r.len()).unwrap_or(0);
            let info = StatusInfo {
                pid: std::process::id(),
                socket_path: state.paths.socket_path().display().to_string(),
                db_path: state.paths.db_path().display().to_string(),
                online_agents,
                total_agents: all_agents.len(),
                live_subscribers,
                total_messages,
                latest_message_id,
                active_reservations,
            };
            BrokerResponse::ok(serde_json::to_value(info).unwrap_or_default())
        }
        BrokerRequest::Snapshot { limit } => {
            let live_subscribers = state.subscribers.read().await.len();
            let mut store = match state.store.lock() {
                Ok(g) => g,
                Err(_) => return BrokerResponse::err("store mutex poisoned"),
            };
            let agents = match store.list_agents(true) {
                Ok(a) => a,
                Err(e) => return BrokerResponse::err(e),
            };
            let channels = store.list_channels().unwrap_or_default();
            let reservations = store.list_reservations().unwrap_or_default();
            let messages = store
                .read_history(None, None, None, None, limit.unwrap_or(500))
                .unwrap_or_default();
            let online_agents = agents.iter().filter(|a| a.status == "online").count();
            let total_messages = store.total_messages().unwrap_or(0);
            let latest_message_id = store.latest_message_id().unwrap_or(0);
            let status = StatusInfo {
                pid: std::process::id(),
                socket_path: state.paths.socket_path().display().to_string(),
                db_path: state.paths.db_path().display().to_string(),
                online_agents,
                total_agents: agents.len(),
                live_subscribers,
                total_messages,
                latest_message_id,
                active_reservations: reservations.len(),
            };
            BrokerResponse::ok(serde_json::json!({
                "status": status,
                "agents": agents,
                "channels": channels,
                "messages": messages,
                "reservations": reservations,
            }))
        }
        BrokerRequest::RegisterAgent {
            name,
            client,
            channels,
            workspace,
        } => {
            let resp_val = {
                let mut store = match state.store.lock() {
                    Ok(g) => g,
                    Err(_) => return BrokerResponse::err("store mutex poisoned"),
                };
                let agent = match store.register_agent(
                    &name,
                    client.as_deref(),
                    channels.as_deref(),
                    workspace.as_deref(),
                ) {
                    Ok(a) => a,
                    Err(e) => return BrokerResponse::err(e),
                };
                let latest_message_id = store.latest_message_id().unwrap_or(0);
                let peers = store.list_agents(false).unwrap_or_default();
                let all_channels = store.list_channels().unwrap_or_default();
                let reservations = store.list_reservations().unwrap_or_default();
                serde_json::json!({
                    "agent": agent,
                    "latest_message_id": latest_message_id,
                    "online_peers": peers,
                    "channels": all_channels,
                    "active_reservations": reservations,
                })
            };
            state.notify_state_changed("agent_registered").await;
            BrokerResponse::ok(resp_val)
        }
        BrokerRequest::ListAgents {
            include_offline,
            include_reservations,
        } => {
            let mut store = match state.store.lock() {
                Ok(g) => g,
                Err(_) => return BrokerResponse::err("store mutex poisoned"),
            };
            let agents = match store.list_agents(include_offline) {
                Ok(a) => a,
                Err(e) => return BrokerResponse::err(e),
            };
            let channels = store.list_channels().unwrap_or_default();
            let latest_message_id = store.latest_message_id().unwrap_or(0);
            let mut result = serde_json::json!({
                "agents": agents,
                "channels": channels,
                "latest_message_id": latest_message_id,
            });
            if include_reservations {
                let reservations = store.list_reservations().unwrap_or_default();
                result["reservations"] = serde_json::to_value(reservations).unwrap_or_default();
            }
            BrokerResponse::ok(result)
        }
        BrokerRequest::SendMessage {
            sender,
            recipient,
            channel,
            thread_id,
            body,
            mentions,
            meta,
        } => {
            let msg = {
                let mut store = match state.store.lock() {
                    Ok(g) => g,
                    Err(_) => return BrokerResponse::err("store mutex poisoned"),
                };
                match store.insert_message(
                    &sender,
                    recipient.as_deref(),
                    channel.as_deref(),
                    thread_id.as_deref(),
                    &body,
                    &mentions,
                    &meta,
                ) {
                    Ok(m) => Arc::new(m),
                    Err(e) => return BrokerResponse::err(e),
                }
            };
            let delivered_to = state.fanout(Arc::clone(&msg)).await;
            BrokerResponse::ok(serde_json::json!({
                "message": *msg,
                "delivered_to": delivered_to,
            }))
        }
        BrokerRequest::ReadHistory {
            channel,
            agent,
            thread_id,
            after_id,
            limit,
            reader_agent,
        } => {
            let (messages, latest_message_id, marked_info) = {
                let mut store = match state.store.lock() {
                    Ok(g) => g,
                    Err(_) => return BrokerResponse::err("store mutex poisoned"),
                };
                let mut messages = match store.read_history(
                    channel.as_deref(),
                    agent.as_deref(),
                    thread_id.as_deref(),
                    after_id,
                    limit.unwrap_or(50),
                ) {
                    Ok(m) => m,
                    Err(e) => return BrokerResponse::err(e),
                };
                let mut marked_info: Option<(Vec<i64>, String, i64)> = None;
                if let Some(reader) = reader_agent.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    let ids: Vec<i64> = messages
                        .iter()
                        .filter(|m| m.sender != reader)
                        .map(|m| m.id)
                        .collect();
                    if let Ok((marked, ts)) = store.mark_messages_read(reader, &ids) {
                        if !marked.is_empty() {
                            let _ = store.attach_read_receipts(&mut messages);
                            marked_info = Some((marked, reader.to_string(), ts));
                        }
                    }
                }
                let latest_message_id = store.latest_message_id().unwrap_or(0);
                (messages, latest_message_id, marked_info)
            };
            if let Some((ids, reader, ts)) = marked_info {
                state.notify_read_receipt(ids, &reader, ts).await;
            }
            BrokerResponse::ok(serde_json::json!({
                "messages": messages,
                "latest_message_id": latest_message_id,
            }))
        }
        BrokerRequest::MarkRead {
            agent,
            message_ids,
            up_to_id,
            channel,
        } => {
            let res = {
                let mut store = match state.store.lock() {
                    Ok(g) => g,
                    Err(_) => return BrokerResponse::err("store mutex poisoned"),
                };
                if !message_ids.is_empty() {
                    store.mark_messages_read(&agent, &message_ids)
                } else if let Some(up_to) = up_to_id {
                    store.mark_read_up_to(&agent, up_to, channel.as_deref())
                } else {
                    Ok((Vec::new(), crate::protocol::now_ms()))
                }
            };
            match res {
                Ok((marked_ids, read_at_ms)) => {
                    state
                        .notify_read_receipt(marked_ids.clone(), &agent, read_at_ms)
                        .await;
                    BrokerResponse::ok(serde_json::json!({
                        "agent": agent,
                        "marked_ids": marked_ids,
                        "read_at_ms": read_at_ms,
                    }))
                }
                Err(e) => BrokerResponse::err(e),
            }
        }
        BrokerRequest::ReserveFiles {
            agent,
            paths,
            ttl_seconds,
            exclusive,
            reason,
        } => {
            let res = {
                let mut store = match state.store.lock() {
                    Ok(g) => g,
                    Err(_) => return BrokerResponse::err("store mutex poisoned"),
                };
                store.reserve_files(
                    &agent,
                    &paths,
                    ttl_seconds.unwrap_or(600),
                    exclusive,
                    reason.as_deref(),
                )
            };
            match res {
                Ok(r) => {
                    if r.granted {
                        state.notify_state_changed("reservations_updated").await;
                    }
                    BrokerResponse::ok(serde_json::to_value(r).unwrap_or_default())
                }
                Err(e) => BrokerResponse::err(e),
            }
        }
        BrokerRequest::ReleaseFiles { agent, paths } => {
            let res = {
                let mut store = match state.store.lock() {
                    Ok(g) => g,
                    Err(_) => return BrokerResponse::err("store mutex poisoned"),
                };
                store.release_files(&agent, paths.as_deref())
            };
            match res {
                Ok((released_count, remaining)) => {
                    if released_count > 0 {
                        state.notify_state_changed("reservations_updated").await;
                    }
                    BrokerResponse::ok(serde_json::json!({
                        "released_count": released_count,
                        "remaining": remaining,
                    }))
                }
                Err(e) => BrokerResponse::err(e),
            }
        }
        BrokerRequest::Subscribe { .. } => BrokerResponse::err("handled separately"),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_subscribe(
    state: Arc<BrokerState>,
    mut reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    mut write_half: tokio::net::unix::OwnedWriteHalf,
    mut shutdown_rx: watch::Receiver<bool>,
    agent: String,
    client: Option<String>,
    channels: Vec<String>,
    after_id: Option<i64>,
    one_shot: bool,
    include_self: bool,
    track_presence: bool,
    watch_state: bool,
) {
    let norm_channels: Vec<String> = {
        let mut c: Vec<String> = channels
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if c.is_empty() {
            c.push("general".to_string());
        }
        c.sort();
        c.dedup();
        c
    };

    // 1. Register in live hub BEFORE querying SQLite backlog so no message can slip in between.
    let sub_id = state.next_sub_id.fetch_add(1, Ordering::Relaxed);
    let (tx, mut rx) = mpsc::unbounded_channel::<SubDelivery>();
    {
        let mut subs = state.subscribers.write().await;
        subs.insert(
            sub_id,
            Subscriber {
                agent: agent.clone(),
                channels: norm_channels.clone(),
                include_self,
                watch_state,
                tx,
            },
        );
    }

    // 2. Track presence + snapshot backlog from SQLite.
    let init_result: Result<(i64, i64, Vec<Message>), String> = (|| {
        let mut store = state
            .store
            .lock()
            .map_err(|_| "store mutex poisoned".to_string())?;
        if track_presence && !agent.trim().is_empty() {
            store.agent_connect(&agent, client.as_deref(), &norm_channels)?;
        }
        let latest = store.latest_message_id()?;
        let effective_after = after_id.unwrap_or(latest);
        let backlog = if effective_after < latest {
            store.messages_for_subscriber_after(
                &agent,
                &norm_channels,
                effective_after,
                include_self,
                200,
            )?
        } else {
            Vec::new()
        };
        Ok((effective_after, latest, backlog))
    })();

    if track_presence && !agent.trim().is_empty() {
        state.notify_state_changed("agent_connected").await;
    }

    let (effective_after, latest, backlog) = match init_result {
        Ok(v) => v,
        Err(e) => {
            let _ = write_json_line(&mut write_half, &BrokerEvent::Error { error: e }).await;
            cleanup_subscriber(&state, sub_id, &agent, track_presence).await;
            return;
        }
    };

    // 3. Emit subscribed ack + any backlog messages.
    if write_json_line(
        &mut write_half,
        &BrokerEvent::Subscribed {
            after_id: effective_after,
            latest_message_id: latest,
        },
    )
    .await
    .is_err()
    {
        cleanup_subscriber(&state, sub_id, &agent, track_presence).await;
        return;
    }

    let mut max_sent_id = effective_after;
    let mut delivered_backlog_ids: Vec<i64> = Vec::new();
    for msg in backlog {
        if msg.id > max_sent_id {
            max_sent_id = msg.id;
            if !agent.trim().is_empty() && msg.sender != agent {
                delivered_backlog_ids.push(msg.id);
            }
            if write_json_line(&mut write_half, &BrokerEvent::Message { message: msg })
                .await
                .is_err()
            {
                cleanup_subscriber(&state, sub_id, &agent, track_presence).await;
                return;
            }
        }
    }

    if !delivered_backlog_ids.is_empty() {
        let marked = state
            .store
            .lock()
            .ok()
            .and_then(|mut s| s.mark_messages_read(&agent, &delivered_backlog_ids).ok());
        if let Some((ids, ts)) = marked {
            state.notify_read_receipt(ids, &agent, ts).await;
        }
    }

    if one_shot && max_sent_id > effective_after {
        let _ = write_json_line(&mut write_half, &BrokerEvent::Done).await;
        cleanup_subscriber(&state, sub_id, &agent, track_presence).await;
        return;
    }

    // 4. Zero-polling kernel kqueue wait until a message arrives, client disconnects, or shutdown.
    let mut eof_buf = [0u8; 64];
    loop {
        tokio::select! {
            maybe_item = rx.recv() => {
                match maybe_item {
                    Some(SubDelivery::Message(msg)) => {
                        if msg.id <= max_sent_id {
                            continue;
                        }
                        max_sent_id = msg.id;
                        if write_json_line(&mut write_half, &BrokerEvent::Message { message: (*msg).clone() }).await.is_err() {
                            break;
                        }
                        if !agent.trim().is_empty() && msg.sender != agent {
                            let marked = state
                                .store
                                .lock()
                                .ok()
                                .and_then(|mut s| s.mark_messages_read(&agent, &[msg.id]).ok());
                            if let Some((ids, ts)) = marked {
                                state.notify_read_receipt(ids, &agent, ts).await;
                            }
                        }
                        if one_shot {
                            let _ = write_json_line(&mut write_half, &BrokerEvent::Done).await;
                            break;
                        }
                    }
                    Some(SubDelivery::ReadReceipt { message_ids, agent: reader, read_at_ms }) => {
                        if write_json_line(&mut write_half, &BrokerEvent::ReadReceipt {
                            message_ids,
                            agent: reader,
                            read_at_ms,
                        }).await.is_err() {
                            break;
                        }
                    }
                    Some(SubDelivery::StateChanged(reason)) => {
                        if write_json_line(&mut write_half, &BrokerEvent::StateChanged { reason }).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
            read_res = reader.read(&mut eof_buf) => {
                match read_res {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }

    cleanup_subscriber(&state, sub_id, &agent, track_presence).await;
}

async fn cleanup_subscriber(
    state: &Arc<BrokerState>,
    sub_id: u64,
    agent: &str,
    track_presence: bool,
) {
    {
        let mut subs = state.subscribers.write().await;
        subs.remove(&sub_id);
    }
    if track_presence && !agent.trim().is_empty() {
        if let Ok(mut store) = state.store.lock() {
            let _ = store.agent_disconnect(agent);
        }
        state.notify_state_changed("agent_disconnected").await;
    }
}

async fn write_json_line<T: serde::Serialize>(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    val: &T,
) -> std::io::Result<()> {
    let mut bytes = serde_json::to_vec(val)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await
}
