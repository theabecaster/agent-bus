use crate::client::{SubscriptionStream, rpc};
use crate::paths::BusPaths;
use crate::protocol::{BrokerEvent, BrokerRequest};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;

const UI_HTML: &str = include_str!("ui.html");

#[derive(Clone, Debug)]
struct SseFrame {
    event: String,
    data: String,
}

pub async fn run_ui(
    paths: BusPaths,
    host: String,
    port: u16,
    open_browser: bool,
) -> Result<(), String> {
    let bind_addr = format!("{host}:{port}");
    let listener = TcpListener::bind(&bind_addr)
        .await
        .map_err(|e| format!("bind ui server on {bind_addr}: {e}"))?;
    let actual_addr = listener
        .local_addr()
        .map_err(|e| format!("read bound addr: {e}"))?;
    let url = format!("http://{actual_addr}");

    // Ensure broker is reachable right away.
    let _ = rpc(&paths, &BrokerRequest::Ping).await?;

    let (tx, _rx) = broadcast::channel::<SseFrame>(256);

    // Single zero-polling wildcard observer connection to the broker; fans out to all SSE clients.
    let relay_paths = paths.clone();
    let relay_tx = tx.clone();
    tokio::spawn(async move {
        broker_to_sse_relay(relay_paths, relay_tx).await;
    });

    eprintln!("agent-bus UI (read-only observer) listening on {url}");
    eprintln!("Close this process anytime (Ctrl+C) — the broker keeps running in the background.");

    if open_browser {
        open_url(&url);
    }

    let paths = Arc::new(paths);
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
                        let p = Arc::clone(&paths);
                        let btx = tx.clone();
                        tokio::spawn(async move {
                            let _ = handle_http(stream, p, btx).await;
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

async fn broker_to_sse_relay(paths: BusPaths, tx: broadcast::Sender<SseFrame>) {
    let mut last_id: Option<i64> = None;
    let mut backoff_ms = 150u64;

    loop {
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
                backoff_ms = 150;
                if last_id.is_none() {
                    last_id = Some(effective_after);
                } else if let Ok(snap) =
                    rpc(&paths, &BrokerRequest::Snapshot { limit: Some(500) }).await
                {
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
                        Ok(Some(BrokerEvent::StateChanged { reason })) => {
                            if let Ok(snap) =
                                rpc(&paths, &BrokerRequest::Snapshot { limit: Some(500) }).await
                            {
                                let _ = tx.send(SseFrame {
                                    event: "state".to_string(),
                                    data: serde_json::json!({
                                        "reason": reason,
                                        "status": snap["status"],
                                        "agents": snap["agents"],
                                        "channels": snap["channels"],
                                        "reservations": snap["reservations"],
                                    })
                                    .to_string(),
                                });
                            }
                        }
                        Ok(Some(BrokerEvent::Done)) | Ok(None) | Err(_) => break,
                        Ok(Some(_)) => {}
                    }
                }
            }
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms * 2).min(2000);
            }
        }
    }
}

async fn handle_http(
    mut stream: TcpStream,
    paths: Arc<BusPaths>,
    tx: broadcast::Sender<SseFrame>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(&mut stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await? == 0 {
        return Ok(());
    }

    // Drain request headers (capped so malformed requests can't hang or bloat memory).
    let mut header_line = String::new();
    for _ in 0..64 {
        header_line.clear();
        let n = reader.read_line(&mut header_line).await?;
        if n == 0 || header_line == "\r\n" || header_line == "\n" {
            break;
        }
    }

    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("/");
    let path = raw_path.split('?').next().unwrap_or("/");

    // Strictly read-only observer: reject every mutating HTTP method.
    if method != "GET" && method != "HEAD" {
        return write_http_response(
            &mut stream,
            "405 Method Not Allowed",
            "application/json; charset=utf-8",
            br#"{"error":"read-only observer: only GET is allowed"}"#,
        )
        .await;
    }

    match path {
        "/" | "/index.html" => {
            write_http_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                UI_HTML.as_bytes(),
            )
            .await
        }
        "/api/snapshot" => match rpc(&paths, &BrokerRequest::Snapshot { limit: Some(500) }).await {
            Ok(snap) => {
                let body = snap.to_string();
                write_http_response(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    body.as_bytes(),
                )
                .await
            }
            Err(e) => {
                let body = serde_json::json!({ "error": e }).to_string();
                write_http_response(
                    &mut stream,
                    "503 Service Unavailable",
                    "application/json; charset=utf-8",
                    body.as_bytes(),
                )
                .await
            }
        },
        "/api/events" => handle_sse(stream, paths, tx).await,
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

async fn handle_sse(
    mut stream: TcpStream,
    paths: Arc<BusPaths>,
    tx: broadcast::Sender<SseFrame>,
) -> std::io::Result<()> {
    let mut rx = tx.subscribe();

    let headers = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/event-stream; charset=utf-8\r\n",
        "Cache-Control: no-cache, no-transform\r\n",
        "Connection: keep-alive\r\n",
        "X-Accel-Buffering: no\r\n",
        "\r\n"
    );
    stream.write_all(headers.as_bytes()).await?;

    // Send initial snapshot immediately over SSE so the browser renders on first paint.
    if let Ok(snap) = rpc(&paths, &BrokerRequest::Snapshot { limit: Some(500) }).await {
        let frame = format!("event: snapshot\ndata: {}\n\n", snap);
        stream.write_all(frame.as_bytes()).await?;
        stream.flush().await?;
    }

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
                if let Ok(snap) = rpc(&paths, &BrokerRequest::Snapshot { limit: Some(500) }).await {
                    let payload = format!("event: snapshot\ndata: {}\n\n", snap);
                    if stream.write_all(payload.as_bytes()).await.is_err() {
                        break;
                    }
                    let _ = stream.flush().await;
                }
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
