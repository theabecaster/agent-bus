mod broker;
mod client;
mod db;
mod mcp;
mod paths;
mod protocol;
mod setup;
mod ui;

use crate::client::{SubscriptionStream, rpc, rpc_existing};
use crate::mcp::McpConfig;
use crate::paths::{BusPaths, chmod_0600, set_private_umask};
use crate::protocol::{BrokerEvent, BrokerRequest, Message, format_iso8601_utc};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().collect();
    let prog = raw_args
        .first()
        .and_then(|s| Path::new(s).file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("agent-bus");

    // Busybox-style argv[0] dispatch so `agent-bus-wait` and `agent-bus-mcp` symlinks
    // have zero wrapper overhead.
    let (cmd, rest): (&str, &[String]) = match prog {
        "agent-bus-wait" if raw_args.get(1).map(String::as_str) != Some("broker") => {
            ("wait", &raw_args[1..])
        }
        "agent-bus-mcp" if raw_args.get(1).map(String::as_str) != Some("broker") => {
            ("mcp", &raw_args[1..])
        }
        "agent-bus-ui" if raw_args.get(1).map(String::as_str) != Some("broker") => {
            ("ui", &raw_args[1..])
        }
        _ => {
            if raw_args.len() < 2 || raw_args[1].starts_with("-psn_") {
                // Running `agent-bus` with no args (or launched from macOS AgentBus.app) opens the UI.
                ("ui-default", &raw_args[1..])
            } else {
                (raw_args[1].as_str(), &raw_args[2..])
            }
        }
    };

    if matches!(cmd, "-h" | "--help" | "help") {
        print_usage();
        return ExitCode::SUCCESS;
    }

    // Single-threaded Tokio kqueue runtime: 1 OS thread, ~2-3 MB RSS, 0% idle CPU.
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("agent-bus: failed to create async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };

    match rt.block_on(dispatch(cmd, rest)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("agent-bus: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn dispatch(cmd: &str, args: &[String]) -> Result<ExitCode, String> {
    match cmd {
        "broker" => cmd_broker(args).await,
        "mcp" => cmd_mcp(args).await,
        "ui" => cmd_ui(args).await,
        "ui-default" => cmd_ui(&["--open".to_string()]).await,
        "setup" => cmd_setup(args),
        "register" => cmd_register(args).await,
        "wait" => cmd_wait(args).await,
        "send" => cmd_send(args).await,
        "read" => cmd_read(args).await,
        "history" => cmd_history(args).await,
        "agents" => cmd_agents(args).await,
        "reserve" => cmd_reserve(args).await,
        "release" => cmd_release(args).await,
        "status" => cmd_status(args).await,
        "snapshot" => cmd_snapshot(args).await,
        "stop" => cmd_stop(args).await,
        "hook-check" => cmd_hook_check(args).await,
        other => Err(format!(
            "unknown subcommand '{other}'. Run `agent-bus --help`."
        )),
    }
}

fn next_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    *i += 1;
    args.get(*i)
        .map(|s| s.as_str())
        .ok_or_else(|| format!("missing value for {flag}"))
}

async fn cmd_broker(args: &[String]) -> Result<ExitCode, String> {
    let mut dir: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => dir = Some(PathBuf::from(next_val(args, &mut i, "--dir")?)),
            "-h" | "--help" => {
                println!("Usage: agent-bus broker [--dir <path>]");
                return Ok(ExitCode::SUCCESS);
            }
            other => return Err(format!("unknown flag for broker: {other}")),
        }
        i += 1;
    }
    let paths = BusPaths::resolve(dir).map_err(|e| e.to_string())?;
    broker::run_broker(paths).await?;
    Ok(ExitCode::SUCCESS)
}

async fn cmd_mcp(args: &[String]) -> Result<ExitCode, String> {
    let mut dir: Option<PathBuf> = None;
    let mut enable_channel = true;
    let mut client_name: Option<String> = None;
    let mut initial_agent: Option<String> = std::env::var("AGENT_BUS_AGENT")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut initial_channels: Vec<String> = std::env::var("AGENT_BUS_CHANNELS")
        .ok()
        .map(|s| {
            s.split(',')
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => dir = Some(PathBuf::from(next_val(args, &mut i, "--dir")?)),
            "--channel" => enable_channel = true,
            "--no-channel" => enable_channel = false,
            "--client" => client_name = Some(next_val(args, &mut i, "--client")?.to_string()),
            "--agent" => initial_agent = Some(next_val(args, &mut i, "--agent")?.to_string()),
            "--channel-name" => {
                initial_channels.push(next_val(args, &mut i, "--channel-name")?.to_string())
            }
            "-h" | "--help" => {
                println!(
                    "Usage: agent-bus-mcp [--dir <path>] [--client <name>] [--agent <name>] [--channel | --no-channel]"
                );
                return Ok(ExitCode::SUCCESS);
            }
            other => return Err(format!("unknown flag for mcp: {other}")),
        }
        i += 1;
    }

    let paths = BusPaths::resolve(dir).map_err(|e| e.to_string())?;
    mcp::run_mcp(McpConfig {
        paths,
        enable_channel,
        client_name,
        initial_agent,
        initial_channels,
    })
    .await?;
    Ok(ExitCode::SUCCESS)
}

async fn cmd_ui(args: &[String]) -> Result<ExitCode, String> {
    let mut dir: Option<PathBuf> = None;
    let mut host = "127.0.0.1".to_string();
    let mut port: u16 = 4747;
    let mut open_browser = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => dir = Some(PathBuf::from(next_val(args, &mut i, "--dir")?)),
            "--host" => host = next_val(args, &mut i, "--host")?.to_string(),
            "--port" | "-p" => {
                let raw = next_val(args, &mut i, "--port")?;
                port = raw
                    .parse::<u16>()
                    .map_err(|_| format!("invalid --port: {raw}"))?;
            }
            "--open" => open_browser = true,
            "-h" | "--help" => {
                println!(
                    "Usage: agent-bus ui [--port 4747] [--host 127.0.0.1] [--open] [--dir <path>]"
                );
                return Ok(ExitCode::SUCCESS);
            }
            other => return Err(format!("unknown flag for ui: {other}")),
        }
        i += 1;
    }

    let paths = BusPaths::resolve(dir).map_err(|e| e.to_string())?;
    ui::run_ui(paths, host, port, open_browser).await?;
    Ok(ExitCode::SUCCESS)
}

fn cmd_setup(args: &[String]) -> Result<ExitCode, String> {
    let mut only: Vec<setup::Harness> = Vec::new();
    let mut dry_run = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--only" => {
                let raw = next_val(args, &mut i, "--only")?;
                for part in raw.split(',') {
                    let h = setup::Harness::parse(part).ok_or_else(|| {
                        format!(
                            "unknown harness '{part}' (expected: claude, antigravity, codex, opencode)"
                        )
                    })?;
                    only.push(h);
                }
            }
            "--all" => {
                only = vec![
                    setup::Harness::Claude,
                    setup::Harness::Antigravity,
                    setup::Harness::Codex,
                    setup::Harness::OpenCode,
                ];
            }
            "--dry-run" => dry_run = true,
            "-h" | "--help" => {
                println!(
                    "Usage: agent-bus setup [--only claude,antigravity,codex,opencode | --all] [--dry-run]"
                );
                return Ok(ExitCode::SUCCESS);
            }
            other => return Err(format!("unknown flag for setup: {other}")),
        }
        i += 1;
    }

    setup::run_setup(if only.is_empty() { None } else { Some(only) }, dry_run)?;
    Ok(ExitCode::SUCCESS)
}

async fn cmd_snapshot(args: &[String]) -> Result<ExitCode, String> {
    let mut dir: Option<PathBuf> = None;
    let mut limit: Option<usize> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => dir = Some(PathBuf::from(next_val(args, &mut i, "--dir")?)),
            "--limit" | "-n" => {
                let raw = next_val(args, &mut i, "--limit")?;
                limit = Some(
                    raw.parse::<usize>()
                        .map_err(|_| format!("invalid --limit: {raw}"))?,
                );
            }
            other => return Err(format!("unknown flag for snapshot: {other}")),
        }
        i += 1;
    }
    let paths = BusPaths::resolve(dir).map_err(|e| e.to_string())?;
    let res = rpc(&paths, &BrokerRequest::Snapshot { limit }).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&res).unwrap_or_default()
    );
    Ok(ExitCode::SUCCESS)
}

async fn cmd_register(args: &[String]) -> Result<ExitCode, String> {
    let mut dir: Option<PathBuf> = None;
    let mut name: Option<String> = std::env::var("AGENT_BUS_AGENT")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut client: Option<String> = Some("cli".to_string());
    let mut channels: Vec<String> = Vec::new();
    let mut workspace: Option<String> = std::env::current_dir()
        .ok()
        .map(|p| p.display().to_string());

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => dir = Some(PathBuf::from(next_val(args, &mut i, "--dir")?)),
            "--name" | "--agent" | "-a" => name = Some(next_val(args, &mut i, "--name")?.to_string()),
            "--client" => client = Some(next_val(args, &mut i, "--client")?.to_string()),
            "--channel" | "-c" => {
                channels.push(next_val(args, &mut i, "--channel")?.to_string())
            }
            "--workspace" | "-w" => {
                workspace = Some(next_val(args, &mut i, "--workspace")?.to_string())
            }
            "-h" | "--help" => {
                println!(
                    "Usage: agent-bus register --name <handle> [--client <name>] [--channel <ch>...] [--workspace <path>]"
                );
                return Ok(ExitCode::SUCCESS);
            }
            other => return Err(format!("unknown flag for register: {other}")),
        }
        i += 1;
    }

    let name = name
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "missing required --name <handle>".to_string())?;
    let paths = BusPaths::resolve(dir).map_err(|e| e.to_string())?;
    let res = rpc(
        &paths,
        &BrokerRequest::RegisterAgent {
            name,
            client,
            channels: if channels.is_empty() {
                None
            } else {
                Some(channels)
            },
            workspace,
        },
    )
    .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&res).unwrap_or_default()
    );
    Ok(ExitCode::SUCCESS)
}

async fn cmd_wait(args: &[String]) -> Result<ExitCode, String> {
    let mut dir: Option<PathBuf> = None;
    let mut agent: Option<String> = std::env::var("AGENT_BUS_AGENT")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut channels: Vec<String> = Vec::new();
    let mut after_id: Option<i64> = None;
    let mut timeout_secs: Option<u64> = None;
    let mut format = "text".to_string();
    let mut include_self = false;
    let mut stream_mode = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => dir = Some(PathBuf::from(next_val(args, &mut i, "--dir")?)),
            "--agent" | "-a" => agent = Some(next_val(args, &mut i, "--agent")?.to_string()),
            "--channel" | "-c" => {
                channels.push(next_val(args, &mut i, "--channel")?.to_string())
            }
            "--after" => {
                let raw = next_val(args, &mut i, "--after")?;
                after_id = Some(
                    raw.parse::<i64>()
                        .map_err(|_| format!("invalid --after id: {raw}"))?,
                );
            }
            "--timeout" | "-t" => {
                let raw = next_val(args, &mut i, "--timeout")?;
                timeout_secs = Some(
                    raw.parse::<u64>()
                        .map_err(|_| format!("invalid --timeout seconds: {raw}"))?,
                );
            }
            "--format" | "-f" => format = next_val(args, &mut i, "--format")?.to_string(),
            "--include-self" => include_self = true,
            "--stream" => stream_mode = true,
            "-h" | "--help" => {
                println!(
                    "Usage: agent-bus-wait --agent <name> [--after <id>] [--channel <ch>...] [--timeout <secs>] [--format text|json] [--stream] [--include-self] [--dir <path>]"
                );
                return Ok(ExitCode::SUCCESS);
            }
            other => return Err(format!("unknown flag for wait: {other}")),
        }
        i += 1;
    }

    let agent = agent
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "missing required --agent <name>".to_string())?;
    if channels.is_empty() {
        channels.push("general".to_string());
    }
    let paths = BusPaths::resolve(dir).map_err(|e| e.to_string())?;

    let (mut sub, _effective_after, _latest) = SubscriptionStream::connect(
        &paths,
        agent,
        Some("waiter".to_string()),
        channels,
        after_id,
        !stream_mode,
        include_self,
        false,
        false,
    )
    .await?;

    let mut received: Vec<Message> = Vec::new();

    let wait_future = async {
        loop {
            match sub.next_event().await? {
                Some(BrokerEvent::Message { message }) => {
                    if stream_mode {
                        print_single_message(&message, &format);
                    } else {
                        received.push(message);
                    }
                }
                Some(BrokerEvent::Done) | None => break,
                Some(BrokerEvent::Error { error }) => return Err(error),
                Some(BrokerEvent::Subscribed { .. })
                | Some(BrokerEvent::StateChanged { .. })
                | Some(BrokerEvent::ReadReceipt { .. }) => {}
            }
        }
        Ok::<(), String>(())
    };

    if let Some(secs) = timeout_secs {
        match tokio::time::timeout(Duration::from_secs(secs), wait_future).await {
            Ok(res) => res?,
            Err(_) => {
                if received.is_empty() {
                    return Ok(ExitCode::from(124));
                }
            }
        }
    } else {
        wait_future.await?;
    }

    if !stream_mode && !received.is_empty() {
        if format == "json" {
            if received.len() == 1 {
                println!(
                    "{}",
                    serde_json::to_string(&received[0]).unwrap_or_default()
                );
            } else {
                println!("{}", serde_json::to_string(&received).unwrap_or_default());
            }
        } else {
            let mut max_id = 0i64;
            for msg in &received {
                if msg.id > max_id {
                    max_id = msg.id;
                }
                print_single_message(msg, "text");
            }
            println!("NEXT_AFTER_ID={max_id}");
        }
    }

    Ok(ExitCode::SUCCESS)
}

async fn cmd_send(args: &[String]) -> Result<ExitCode, String> {
    let mut dir: Option<PathBuf> = None;
    let mut from: Option<String> = std::env::var("AGENT_BUS_AGENT")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut to: Option<String> = None;
    let mut channel: Option<String> = None;
    let mut thread_id: Option<String> = None;
    let mut body_parts: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => dir = Some(PathBuf::from(next_val(args, &mut i, "--dir")?)),
            "--from" | "-f" => from = Some(next_val(args, &mut i, "--from")?.to_string()),
            "--to" | "-t" => to = Some(next_val(args, &mut i, "--to")?.to_string()),
            "--channel" | "-c" => channel = Some(next_val(args, &mut i, "--channel")?.to_string()),
            "--thread" => thread_id = Some(next_val(args, &mut i, "--thread")?.to_string()),
            "-h" | "--help" => {
                println!(
                    "Usage: agent-bus send --from <agent> [--to <peer>] [--channel <ch>] [--thread <id>] <message>"
                );
                return Ok(ExitCode::SUCCESS);
            }
            arg => body_parts.push(arg.to_string()),
        }
        i += 1;
    }

    let sender = from.ok_or_else(|| "missing --from <agent>".to_string())?;
    let body = body_parts.join(" ");
    if body.trim().is_empty() {
        return Err("message body must not be empty".to_string());
    }
    let paths = BusPaths::resolve(dir).map_err(|e| e.to_string())?;
    let res = rpc(
        &paths,
        &BrokerRequest::SendMessage {
            sender,
            recipient: to,
            channel,
            thread_id,
            body,
            mentions: Vec::new(),
            meta: BTreeMap::new(),
        },
    )
    .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&res).unwrap_or_default()
    );
    Ok(ExitCode::SUCCESS)
}

async fn cmd_read(args: &[String]) -> Result<ExitCode, String> {
    let mut dir: Option<PathBuf> = None;
    let mut agent: Option<String> = std::env::var("AGENT_BUS_AGENT")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut message_ids: Vec<i64> = Vec::new();
    let mut up_to_id: Option<i64> = None;
    let mut channel: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => dir = Some(PathBuf::from(next_val(args, &mut i, "--dir")?)),
            "--agent" | "-a" => agent = Some(next_val(args, &mut i, "--agent")?.to_string()),
            "--channel" | "-c" => channel = Some(next_val(args, &mut i, "--channel")?.to_string()),
            "--up-to" => {
                let raw = next_val(args, &mut i, "--up-to")?;
                up_to_id = Some(
                    raw.parse::<i64>()
                        .map_err(|_| format!("invalid --up-to: {raw}"))?,
                );
            }
            "--ids" => {
                let raw = next_val(args, &mut i, "--ids")?;
                for part in raw.split(',') {
                    let id = part
                        .trim()
                        .parse::<i64>()
                        .map_err(|_| format!("invalid message id: {part}"))?;
                    message_ids.push(id);
                }
            }
            "-h" | "--help" => {
                println!(
                    "Usage: agent-bus read --agent <name> (--up-to <id> | --ids 1,2,3) [--channel <ch>]"
                );
                return Ok(ExitCode::SUCCESS);
            }
            other => {
                let id = other
                    .parse::<i64>()
                    .map_err(|_| format!("unknown arg for read: {other}"))?;
                message_ids.push(id);
            }
        }
        i += 1;
    }

    let agent = agent.ok_or_else(|| "missing --agent <name>".to_string())?;
    let paths = BusPaths::resolve(dir).map_err(|e| e.to_string())?;
    let res = rpc(
        &paths,
        &BrokerRequest::MarkRead {
            agent,
            message_ids,
            up_to_id,
            channel,
        },
    )
    .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&res).unwrap_or_default()
    );
    Ok(ExitCode::SUCCESS)
}

async fn cmd_history(args: &[String]) -> Result<ExitCode, String> {
    let mut dir: Option<PathBuf> = None;
    let mut channel: Option<String> = None;
    let mut agent: Option<String> = None;
    let mut reader_agent: Option<String> = None;
    let mut thread_id: Option<String> = None;
    let mut after_id: Option<i64> = None;
    let mut limit: Option<usize> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => dir = Some(PathBuf::from(next_val(args, &mut i, "--dir")?)),
            "--channel" | "-c" => channel = Some(next_val(args, &mut i, "--channel")?.to_string()),
            "--agent" | "-a" => agent = Some(next_val(args, &mut i, "--agent")?.to_string()),
            "--as" => reader_agent = Some(next_val(args, &mut i, "--as")?.to_string()),
            "--thread" => thread_id = Some(next_val(args, &mut i, "--thread")?.to_string()),
            "--after" => {
                let raw = next_val(args, &mut i, "--after")?;
                after_id = Some(
                    raw.parse::<i64>()
                        .map_err(|_| format!("invalid --after: {raw}"))?,
                );
            }
            "--limit" | "-n" => {
                let raw = next_val(args, &mut i, "--limit")?;
                limit = Some(
                    raw.parse::<usize>()
                        .map_err(|_| format!("invalid --limit: {raw}"))?,
                );
            }
            "-h" | "--help" => {
                println!(
                    "Usage: agent-bus history [--channel <ch>] [--agent <name>] [--as <reader>] [--thread <id>] [--after <id>] [--limit <n>]"
                );
                return Ok(ExitCode::SUCCESS);
            }
            other => return Err(format!("unknown flag for history: {other}")),
        }
        i += 1;
    }

    let paths = BusPaths::resolve(dir).map_err(|e| e.to_string())?;
    let res = rpc(
        &paths,
        &BrokerRequest::ReadHistory {
            channel,
            agent,
            thread_id,
            after_id,
            limit,
            reader_agent,
        },
    )
    .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&res).unwrap_or_default()
    );
    Ok(ExitCode::SUCCESS)
}

async fn cmd_agents(args: &[String]) -> Result<ExitCode, String> {
    let mut dir: Option<PathBuf> = None;
    let mut include_offline = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => dir = Some(PathBuf::from(next_val(args, &mut i, "--dir")?)),
            "--all" | "--include-offline" => include_offline = true,
            "-h" | "--help" => {
                println!("Usage: agent-bus agents [--all] [--dir <path>]");
                return Ok(ExitCode::SUCCESS);
            }
            other => return Err(format!("unknown flag for agents: {other}")),
        }
        i += 1;
    }
    let paths = BusPaths::resolve(dir).map_err(|e| e.to_string())?;
    let res = rpc(
        &paths,
        &BrokerRequest::ListAgents {
            include_offline,
            include_reservations: true,
        },
    )
    .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&res).unwrap_or_default()
    );
    Ok(ExitCode::SUCCESS)
}

async fn cmd_reserve(args: &[String]) -> Result<ExitCode, String> {
    let mut dir: Option<PathBuf> = None;
    let mut agent: Option<String> = std::env::var("AGENT_BUS_AGENT")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut ttl_seconds: Option<i64> = None;
    let mut exclusive = true;
    let mut reason: Option<String> = None;
    let mut paths_arg: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => dir = Some(PathBuf::from(next_val(args, &mut i, "--dir")?)),
            "--agent" | "-a" => agent = Some(next_val(args, &mut i, "--agent")?.to_string()),
            "--ttl" => {
                let raw = next_val(args, &mut i, "--ttl")?;
                ttl_seconds = Some(raw.parse::<i64>().map_err(|_| format!("invalid --ttl: {raw}"))?);
            }
            "--shared" => exclusive = false,
            "--reason" => reason = Some(next_val(args, &mut i, "--reason")?.to_string()),
            "-h" | "--help" => {
                println!(
                    "Usage: agent-bus reserve --agent <name> [--ttl <secs>] [--shared] [--reason <text>] <path>..."
                );
                return Ok(ExitCode::SUCCESS);
            }
            p => paths_arg.push(p.to_string()),
        }
        i += 1;
    }
    let agent = agent.ok_or_else(|| "missing --agent <name>".to_string())?;
    let paths = BusPaths::resolve(dir).map_err(|e| e.to_string())?;
    let res = rpc(
        &paths,
        &BrokerRequest::ReserveFiles {
            agent,
            paths: paths_arg,
            ttl_seconds,
            exclusive,
            reason,
        },
    )
    .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&res).unwrap_or_default()
    );
    if res.get("granted").and_then(|v| v.as_bool()) == Some(false) {
        return Ok(ExitCode::from(1));
    }
    Ok(ExitCode::SUCCESS)
}

async fn cmd_release(args: &[String]) -> Result<ExitCode, String> {
    let mut dir: Option<PathBuf> = None;
    let mut agent: Option<String> = std::env::var("AGENT_BUS_AGENT")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut paths_arg: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => dir = Some(PathBuf::from(next_val(args, &mut i, "--dir")?)),
            "--agent" | "-a" => agent = Some(next_val(args, &mut i, "--agent")?.to_string()),
            "-h" | "--help" => {
                println!("Usage: agent-bus release --agent <name> [path...]");
                return Ok(ExitCode::SUCCESS);
            }
            p => paths_arg.push(p.to_string()),
        }
        i += 1;
    }
    let agent = agent.ok_or_else(|| "missing --agent <name>".to_string())?;
    let paths = BusPaths::resolve(dir).map_err(|e| e.to_string())?;
    let res = rpc(
        &paths,
        &BrokerRequest::ReleaseFiles {
            agent,
            paths: if paths_arg.is_empty() {
                None
            } else {
                Some(paths_arg)
            },
        },
    )
    .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&res).unwrap_or_default()
    );
    Ok(ExitCode::SUCCESS)
}

async fn cmd_status(args: &[String]) -> Result<ExitCode, String> {
    let mut dir: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => dir = Some(PathBuf::from(next_val(args, &mut i, "--dir")?)),
            other => return Err(format!("unknown flag for status: {other}")),
        }
        i += 1;
    }
    let paths = BusPaths::resolve(dir).map_err(|e| e.to_string())?;
    let res = rpc_existing(&paths, &BrokerRequest::Status).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&res).unwrap_or_default()
    );
    Ok(ExitCode::SUCCESS)
}

async fn cmd_stop(args: &[String]) -> Result<ExitCode, String> {
    let mut dir: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => dir = Some(PathBuf::from(next_val(args, &mut i, "--dir")?)),
            other => return Err(format!("unknown flag for stop: {other}")),
        }
        i += 1;
    }
    let paths = BusPaths::resolve(dir).map_err(|e| e.to_string())?;
    let res = rpc_existing(&paths, &BrokerRequest::Stop).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&res).unwrap_or_default()
    );
    Ok(ExitCode::SUCCESS)
}

/// Non-blocking unread check for Claude Code PostToolUse / Stop hook fallback on
/// already-running sessions launched without `--dangerously-load-development-channels`.
async fn cmd_hook_check(args: &[String]) -> Result<ExitCode, String> {
    let mut dir: Option<PathBuf> = None;
    let mut agent: Option<String> = std::env::var("AGENT_BUS_AGENT")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut channel: Option<String> = Some("general".to_string());

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => dir = Some(PathBuf::from(next_val(args, &mut i, "--dir")?)),
            "--agent" | "-a" => agent = Some(next_val(args, &mut i, "--agent")?.to_string()),
            "--channel" | "-c" => channel = Some(next_val(args, &mut i, "--channel")?.to_string()),
            "-h" | "--help" => {
                println!(
                    "Usage: agent-bus hook-check --agent <name> [--channel <ch>] [--dir <path>]"
                );
                return Ok(ExitCode::SUCCESS);
            }
            other => return Err(format!("unknown flag for hook-check: {other}")),
        }
        i += 1;
    }

    let agent = match agent {
        Some(a) => a,
        None => return Ok(ExitCode::SUCCESS),
    };
    let paths = BusPaths::resolve(dir).map_err(|e| e.to_string())?;

    // Fast path: if broker isn't running yet, don't start it from a hook; exit quietly.
    let res = match rpc_existing(
        &paths,
        &BrokerRequest::ReadHistory {
            channel,
            agent: Some(agent.clone()),
            thread_id: None,
            after_id: Some(read_cursor(&paths, &agent)),
            limit: Some(50),
            reader_agent: Some(agent.clone()),
        },
    )
    .await
    {
        Ok(v) => v,
        Err(_) => return Ok(ExitCode::SUCCESS),
    };

    let messages: Vec<Message> = res
        .get("messages")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    let unread: Vec<&Message> = messages.iter().filter(|m| m.sender != agent).collect();
    if unread.is_empty() {
        return Ok(ExitCode::SUCCESS);
    }

    let mut max_id = read_cursor(&paths, &agent);
    println!("[agent-bus unread messages for {agent}]");
    for msg in unread {
        if msg.id > max_id {
            max_id = msg.id;
        }
        print_single_message(msg, "text");
    }
    let _ = write_cursor(&paths, &agent, max_id);
    Ok(ExitCode::SUCCESS)
}

fn read_cursor(paths: &BusPaths, agent: &str) -> i64 {
    let safe: String = agent
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect();
    let p = paths.cursors_dir().join(format!("{safe}.cursor"));
    fs::read_to_string(p)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0)
}

fn write_cursor(paths: &BusPaths, agent: &str, id: i64) -> std::io::Result<()> {
    set_private_umask();
    let dir = paths.cursors_dir();
    fs::create_dir_all(&dir)?;
    let safe: String = agent
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect();
    let p = dir.join(format!("{safe}.cursor"));
    let mut f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&p)?;
    writeln!(f, "{id}")?;
    let _ = chmod_0600(&p);
    Ok(())
}

fn print_single_message(msg: &Message, format: &str) {
    if format == "json" {
        println!("{}", serde_json::to_string(msg).unwrap_or_default());
        return;
    }
    let ts = format_iso8601_utc(msg.created_at_ms);
    let target = match &msg.recipient {
        Some(to) => format!("-> @{to} (#{})", msg.channel),
        None => format!("-> #{}", msg.channel),
    };
    let thread = match &msg.thread_id {
        Some(th) => format!(" [thread:{th}]"),
        None => String::new(),
    };
    println!(
        "[#{} {}] {} {}{}: {}",
        msg.id, ts, msg.sender, target, thread, msg.body
    );
}

fn print_usage() {
    eprintln!(
        "agent-bus — zero-polling local live bridge for Claude Code, Antigravity & MCP clients

USAGE:
  agent-bus                       (opens the UI directly)
  agent-bus ui [--port 4747] [--host 127.0.0.1] [--open] [--dir <path>]
  agent-bus setup [--only claude,antigravity,codex,opencode | --all] [--dry-run]
  agent-bus broker [--dir <path>]
  agent-bus mcp [--client <name>] [--agent <name>] [--channel | --no-channel] [--dir <path>]
  agent-bus register --name <handle> [--client <name>] [--channel <ch>...] [--workspace <path>]
  agent-bus wait --agent <name> [--after <id>] [--channel <ch>...] [--timeout <secs>] [--format text|json] [--stream]
  agent-bus send --from <agent> [--to <peer>] [--channel <ch>] [--thread <id>] <message>
  agent-bus read --agent <name> (--up-to <id> | --ids 1,2,3) [--channel <ch>]
  agent-bus history [--channel <ch>] [--agent <name>] [--as <reader>] [--thread <id>] [--after <id>] [--limit <n>]
  agent-bus agents [--all]
  agent-bus reserve --agent <name> [--ttl <secs>] [--shared] [--reason <text>] <path>...
  agent-bus release --agent <name> [path...]
  agent-bus status
  agent-bus snapshot [--limit <n>]
  agent-bus stop
  agent-bus hook-check --agent <name> [--channel <ch>]

SYMLINKS:
  agent-bus-wait  -> defaults to `wait`
  agent-bus-mcp   -> defaults to `mcp`
  agent-bus-ui    -> defaults to `ui`

ENVIRONMENT:
  AGENT_BUS_DIR      Override data dir (default ~/.local/share/agent-bus/data)
  AGENT_BUS_AGENT    Default agent handle
  AGENT_BUS_CHANNELS Comma-separated default channels"
    );
}
