use crate::paths::BusPaths;
use crate::protocol::{BrokerEvent, BrokerRequest, BrokerResponse};
use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// Connect to the local broker Unix socket, auto-starting the broker daemon if it is
/// not running (or if a stale socket exists from a prior crash).
pub async fn connect_or_autostart(paths: &BusPaths) -> Result<UnixStream, String> {
    let sock = paths.socket_path();
    if let Ok(stream) = UnixStream::connect(&sock).await {
        return Ok(stream);
    }

    spawn_broker_daemon(paths)?;

    // Wait briefly for the freshly spawned broker to bind the socket (tiny initial backoff).
    let delays_ms = [5u64, 10, 15, 25, 40, 60, 100, 150, 200, 250, 300, 400, 500];
    let mut last_err = String::new();
    for delay in delays_ms {
        tokio::time::sleep(Duration::from_millis(delay)).await;
        match UnixStream::connect(&sock).await {
            Ok(stream) => return Ok(stream),
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(format!(
        "timed out connecting to broker socket {} after auto-start: {last_err}",
        sock.display()
    ))
}

/// Try connecting without auto-starting (useful for `status` / `stop`).
pub async fn connect_existing(paths: &BusPaths) -> Result<UnixStream, String> {
    UnixStream::connect(paths.socket_path())
        .await
        .map_err(|e| format!("broker not running ({}): {e}", paths.socket_path().display()))
}

pub fn spawn_broker_daemon(paths: &BusPaths) -> Result<(), String> {
    paths
        .ensure_dir()
        .map_err(|e| format!("ensure data dir: {e}"))?;
    let exe_raw = std::env::current_exe().map_err(|e| format!("resolve current exe: {e}"))?;
    let exe = std::fs::canonicalize(&exe_raw).unwrap_or(exe_raw);
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(paths.log_path())
        .map_err(|e| format!("open broker log: {e}"))?;
    let log_err = log_file
        .try_clone()
        .map_err(|e| format!("clone broker log fd: {e}"))?;

    let mut cmd = Command::new(exe);
    cmd.arg("broker")
        .arg("--dir")
        .arg(&paths.data_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    // Detach into its own session so it survives parent exit and never gets SIGHUP/SIGINT from callers.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    cmd.spawn()
        .map_err(|e| format!("spawn broker daemon: {e}"))?;
    Ok(())
}

pub async fn rpc(paths: &BusPaths, req: &BrokerRequest) -> Result<serde_json::Value, String> {
    let stream = connect_or_autostart(paths).await?;
    rpc_on_stream(stream, req).await
}

pub async fn rpc_existing(
    paths: &BusPaths,
    req: &BrokerRequest,
) -> Result<serde_json::Value, String> {
    let stream = connect_existing(paths).await?;
    rpc_on_stream(stream, req).await
}

async fn rpc_on_stream(
    mut stream: UnixStream,
    req: &BrokerRequest,
) -> Result<serde_json::Value, String> {
    let mut payload = serde_json::to_vec(req).map_err(|e| format!("encode request: {e}"))?;
    payload.push(b'\n');
    stream
        .write_all(&payload)
        .await
        .map_err(|e| format!("write request: {e}"))?;
    stream
        .flush()
        .await
        .map_err(|e| format!("flush request: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .await
        .map_err(|e| format!("read response: {e}"))?;
    if n == 0 {
        return Err("broker closed connection before replying".to_string());
    }
    let resp: BrokerResponse =
        serde_json::from_str(line.trim()).map_err(|e| format!("decode response: {e}"))?;
    if resp.ok {
        Ok(resp.result.unwrap_or(serde_json::Value::Null))
    } else {
        Err(resp.error.unwrap_or_else(|| "unknown broker error".to_string()))
    }
}

pub struct SubscriptionStream {
    reader: BufReader<UnixStream>,
}

impl SubscriptionStream {
    #[allow(clippy::too_many_arguments)]
    pub async fn connect(
        paths: &BusPaths,
        agent: String,
        client: Option<String>,
        channels: Vec<String>,
        after_id: Option<i64>,
        one_shot: bool,
        include_self: bool,
        track_presence: bool,
        watch_state: bool,
    ) -> Result<(Self, i64, i64), String> {
        let mut stream = connect_or_autostart(paths).await?;
        let req = BrokerRequest::Subscribe {
            agent,
            client,
            channels,
            after_id,
            one_shot,
            include_self,
            track_presence,
            watch_state,
        };
        let mut payload = serde_json::to_vec(&req).map_err(|e| format!("encode subscribe: {e}"))?;
        payload.push(b'\n');
        stream
            .write_all(&payload)
            .await
            .map_err(|e| format!("write subscribe: {e}"))?;
        stream
            .flush()
            .await
            .map_err(|e| format!("flush subscribe: {e}"))?;

        let mut sub = Self {
            reader: BufReader::new(stream),
        };
        match sub.next_event().await? {
            Some(BrokerEvent::Subscribed {
                after_id,
                latest_message_id,
            }) => Ok((sub, after_id, latest_message_id)),
            Some(BrokerEvent::Error { error }) => Err(error),
            other => Err(format!("unexpected initial subscribe frame: {other:?}")),
        }
    }

    pub async fn next_event(&mut self) -> Result<Option<BrokerEvent>, String> {
        let mut line = String::new();
        let n = self
            .reader
            .read_line(&mut line)
            .await
            .map_err(|e| format!("read event: {e}"))?;
        if n == 0 {
            return Ok(None);
        }
        let evt: BrokerEvent =
            serde_json::from_str(line.trim()).map_err(|e| format!("decode event: {e}"))?;
        Ok(Some(evt))
    }
}
