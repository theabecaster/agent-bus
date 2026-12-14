use crate::client::{SubscriptionStream, connect_existing, rpc, rpc_existing};
use crate::paths::BusPaths;
use crate::protocol::{BrokerEvent, BrokerRequest};
use crate::setup::{Harness, inspect_system, install_harnesses_api, uninstall_harness_api};
use serde_json::{Value, json};
use std::fs::File;
use std::io::Read;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;

const UI_HTML_TEMPLATE: &str = include_str!("ui.html");

#[derive(Clone, Debug)]
struct SseFrame {
    event: String,
    data: String,
}

struct UiCtx {
    paths: BusPaths,
    token: String,
    rendered_html: String,
    tx: broadcast::Sender<SseFrame>,
}

pub async fn run_ui(
    paths: BusPaths,
    host: String,
    port: u16,
    open_browser: bool,
) -> Result<(), String> {
    let bind_addr = format!("{host}:{port}");
    let listener = match TcpListener::bind(&bind_addr).await {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && open_browser => {
            // UI is already running on this port — bring the existing instance up in the browser.
            open_url(&format!("http://{bind_addr}"));
            return Ok(());
        }
        Err(e) => return Err(format!("bind ui server on {bind_addr}: {e}")),
    };
    let actual_addr = listener
        .local_addr()
        .map_err(|e| format!("read bound addr: {e}"))?;
    let url = format!("http://{actual_addr}");

    let token = generate_csrf_token();
    let rendered_html = UI_HTML_TEMPLATE.replace("__AGENT_BUS_TOKEN__", &token);
    let (tx, _rx) = broadcast::channel::<SseFrame>(256);

    let ctx = Arc::new(UiCtx {
        paths: paths.clone(),
        token,
        rendered_html,
        tx: tx.clone(),
    });

    // Background wildcard relay: stays dormant when broker is stopped and attaches automatically
    // whenever the broker is running.
    let relay_paths = paths.clone();
    let relay_tx = tx.clone();
    tokio::spawn(async move {
        broker_to_sse_relay(relay_paths, relay_tx).await;
    });

    eprintln!("agent-bus UI listening on {url}");
    eprintln!("Close this window/process anytime (Ctrl+C) — the broker keeps running independently.");

    if open_browser {
        open_url(&url);
    }

    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let c = Arc::clone(&ctx);
                        tokio::spawn(async move {
                            let _ = handle_http(stream, c).await;
                        });
                    }
                    Err(e) => {
                        eprintln!("agent-bus ui accept error: {e}");
                    }
                }
            }
        }
    }

    Ok(())
}

fn generate_csrf_token() -> String {
    let mut buf = [0u8; 16];
    if let Ok(mut f) = File::open("/dev/urandom") {
        let _ = f.read_exact(&mut buf);
    } else {
        let pid = std::process::id().to_le_bytes();
        let now = crate::protocol::now_ms().to_le_bytes();
        buf[0..4].copy_from_slice(&pid);
        buf[4..12].copy_from_slice(&now);
    }
    let mut hex = String::with_capacity(32);
    for b in buf {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

async fn build_snapshot(paths: &BusPaths) -> Value {
    let system = inspect_system().ok();
    match rpc_existing(paths, &BrokerRequest::Snapshot { limit: Some(500) }).await {
        Ok(mut snap) => {
            snap["broker_running"] = json!(true);
            if let Some(sys) = system {
                snap["system"] = serde_json::to_value(sys).unwrap_or(Value::Null);
            }
            snap
        }
        Err(_) => json!({
            "broker_running": false,
            "status": Value::Null,
            "agents": [],
            "channels": [],
            "messages": [],
            "reservations": [],
            "system": system,
        }),
    }
}

async fn broadcast_snapshot(ctx: &UiCtx) {
    let snap = build_snapshot(&ctx.paths).await;
    let _ = ctx.tx.send(SseFrame {
        event: "snapshot".to_string(),
        data: snap.to_string(),
    });
}

async fn broker_to_sse_relay(paths: BusPaths, tx: broadcast::Sender<SseFrame>) {
    let mut last_id: Option<i64> = None;
    let mut was_connected = false;
    let mut backoff_ms = 200u64;

    loop {
        // Check if broker is running WITHOUT auto-starting it (user controls Start/Stop from UI).
        if connect_existing(&paths).await.is_err() {
            if was_connected {
                was_connected = false;
                let snap = build_snapshot(&paths).await;
                let _ = tx.send(SseFrame {
                    event: "snapshot".to_string(),
                    data: snap.to_string(),
                });
            }
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            backoff_ms = (backoff_ms + 200).min(1500);
            continue;
        }

        let conn = SubscriptionStream::connect(
            &paths,
            String::new(),
            Some("ui-observer".to_string()),
            vec!["*".to_string()],
            last_id,
            false,
            true,
            false,
            true,
        )
        .await;

        match conn {
            Ok((mut sub, effective_after, _latest)) => {
                backoff_ms = 200;
                if last_id.is_none() {
                    last_id = Some(effective_after);
                }
                if !was_connected {
                    was_connected = true;
                    let snap = build_snapshot(&paths).await;
                    let _ = tx.send(SseFrame {
                        event: "snapshot".to_string(),
                        data: snap.to_string(),
                    });
                }

                loop {
                    match sub.next_event().await {
                        Ok(Some(BrokerEvent::Message { message })) => {
                            last_id = Some(message.id);
                            if let Ok(data) = serde_json::to_string(&message) {
                                let _ = tx.send(SseFrame {
                                    event: "message".to_string(),
                                    data,
                                });
                            }
                        }
                        Ok(Some(BrokerEvent::ReadReceipt {
                            message_ids,
                            agent,
                            read_at_ms,
                        })) => {
                            let _ = tx.send(SseFrame {
                                event: "read_receipt".to_string(),
                                data: json!({
                                    "message_ids": message_ids,
                                    "agent": agent,
                                    "read_at_ms": read_at_ms,
                                })
                                .to_string(),
                            });
                        }
                        Ok(Some(BrokerEvent::StateChanged { reason })) => {
                            let snap = build_snapshot(&paths).await;
                            let _ = tx.send(SseFrame {
                                event: "state".to_string(),
                                data: json!({
                                    "reason": reason,
                                    "broker_running": snap["broker_running"],
                                    "status": snap["status"],
                                    "agents": snap["agents"],
                                    "channels": snap["channels"],
                                    "reservations": snap["reservations"],
                                    "system": snap["system"],
                                })
                                .to_string(),
                            });
                        }
                        Ok(Some(BrokerEvent::Done)) | Ok(None) | Err(_) => break,
                        Ok(Some(_)) => {}
                    }
                }
            }
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms + 200).min(1500);
            }
        }
    }
}

async fn handle_http(mut stream: TcpStream, ctx: Arc<UiCtx>) -> std::io::Result<()> {
    let mut reader = BufReader::new(&mut stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await? == 0 {
        return Ok(());
    }

    let mut content_length: usize = 0;
    let mut csrf_header = String::new();
    let mut header_line = String::new();
    for _ in 0..64 {
        header_line.clear();
        let n = reader.read_line(&mut header_line).await?;
        if n == 0 || header_line == "\r\n" || header_line == "\n" {
            break;
        }
        if let Some((k, v)) = header_line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "content-length" {
                content_length = val.parse::<usize>().unwrap_or(0).min(64 * 1024);
            } else if key == "x-agentbus-token" {
                csrf_header = val.to_string();
            }
        }
    }

    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body_bytes).await?;
    }
    drop(reader);

    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("/");
    let path = raw_path.split('?').next().unwrap_or("/");

    match (method, path) {
        ("GET" | "HEAD", "/" | "/index.html") => {
            write_http_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                ctx.rendered_html.as_bytes(),
            )
            .await
        }
        ("GET", "/api/snapshot") => {
            let snap = build_snapshot(&ctx.paths).await;
            let body = snap.to_string();
            write_http_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                body.as_bytes(),
            )
            .await
        }
        ("GET", "/api/events") => handle_sse(stream, ctx).await,
        ("POST", "/api/setup/install")
        | ("POST", "/api/setup/uninstall")
        | ("POST", "/api/broker/start")
        | ("POST", "/api/broker/stop")
        | ("POST", "/api/broker/restart") => {
            if csrf_header != ctx.token {
                return write_http_response(
                    &mut stream,
                    "403 Forbidden",
                    "application/json; charset=utf-8",
                    br#"{"error":"invalid or missing X-AgentBus-Token"}"#,
                )
                .await;
            }
            let payload: Value = if body_bytes.is_empty() {
                json!({})
            } else {
                serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}))
            };
            let result = handle_control_action(&ctx, path, &payload).await;
            match result {
                Ok(val) => {
                    broadcast_snapshot(&ctx).await;
                    let body = val.to_string();
                    write_http_response(
                        &mut stream,
                        "200 OK",
                        "application/json; charset=utf-8",
                        body.as_bytes(),
                    )
                    .await
                }
                Err(err) => {
                    let body = json!({ "error": err }).to_string();
                    write_http_response(
                        &mut stream,
                        "500 Internal Server Error",
                        "application/json; charset=utf-8",
                        body.as_bytes(),
                    )
                    .await
                }
            }
        }
        (_, "/api/snapshot" | "/api/events" | "/" | "/index.html") => {
            write_http_response(
                &mut stream,
                "405 Method Not Allowed",
                "application/json; charset=utf-8",
                br#"{"error":"read-only endpoint: only GET is allowed"}"#,
            )
            .await
        }
        ("POST" | "PUT" | "DELETE" | "PATCH", _) => {
            write_http_response(
                &mut stream,
                "405 Method Not Allowed",
                "application/json; charset=utf-8",
                br#"{"error":"read-only chat observer: posting messages is disabled"}"#,
            )
            .await
        }
        _ => {
            write_http_response(
                &mut stream,
                "404 Not Found",
                "text/plain; charset=utf-8",
                b"Not Found",
            )
            .await
        }
    }
}

async fn handle_control_action(ctx: &UiCtx, path: &str, payload: &Value) -> Result<Value, String> {
    match path {
        "/api/setup/install" => {
            let targets: Option<Vec<Harness>> = payload
                .get("harnesses")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().and_then(Harness::parse))
                        .collect()
                });
            let _sys = install_harnesses_api(targets)?;
            // Also ensure the broker is running right after onboarding install.
            let _ = rpc(&ctx.paths, &BrokerRequest::Ping).await?;
            Ok(build_snapshot(&ctx.paths).await)
        }
        "/api/setup/uninstall" => {
            let h_str = payload
                .get("harness")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "missing 'harness'".to_string())?;
            let h = Harness::parse(h_str)
                .ok_or_else(|| format!("unknown harness: {h_str}"))?;
            let _sys = uninstall_harness_api(h)?;
            Ok(build_snapshot(&ctx.paths).await)
        }
        "/api/broker/start" => {
            let _ = rpc(&ctx.paths, &BrokerRequest::Ping).await?;
            Ok(build_snapshot(&ctx.paths).await)
        }
        "/api/broker/stop" => {
            let _ = rpc_existing(&ctx.paths, &BrokerRequest::Stop).await;
            for _ in 0..25 {
                if connect_existing(&ctx.paths).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Ok(build_snapshot(&ctx.paths).await)
        }
        "/api/broker/restart" => {
            let _ = rpc_existing(&ctx.paths, &BrokerRequest::Stop).await;
            for _ in 0..25 {
                if connect_existing(&ctx.paths).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let _ = rpc(&ctx.paths, &BrokerRequest::Ping).await?;
            Ok(build_snapshot(&ctx.paths).await)
        }
        _ => Err("unknown action".to_string()),
    }
}

async fn handle_sse(mut stream: TcpStream, ctx: Arc<UiCtx>) -> std::io::Result<()> {
    let mut rx = ctx.tx.subscribe();

    let headers = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/event-stream; charset=utf-8\r\n",
        "Cache-Control: no-cache, no-transform\r\n",
        "Connection: keep-alive\r\n",
        "X-Accel-Buffering: no\r\n",
        "\r\n"
    );
    stream.write_all(headers.as_bytes()).await?;

    let snap = build_snapshot(&ctx.paths).await;
    let frame = format!("event: snapshot\ndata: {}\n\n", snap);
    stream.write_all(frame.as_bytes()).await?;
    stream.flush().await?;

    loop {
        match rx.recv().await {
            Ok(frame) => {
                let payload = format!("event: {}\ndata: {}\n\n", frame.event, frame.data);
                if stream.write_all(payload.as_bytes()).await.is_err() {
                    break;
                }
                if stream.flush().await.is_err() {
                    break;
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {
                let snap = build_snapshot(&ctx.paths).await;
                let payload = format!("event: snapshot\ndata: {}\n\n", snap);
                if stream.write_all(payload.as_bytes()).await.is_err() {
                    break;
                }
                let _ = stream.flush().await;
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
    Ok(())
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

fn open_url(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("xdg-open").arg(url).spawn();
    }
}
