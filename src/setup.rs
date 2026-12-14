use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const SHARED_SKILL_MD: &str = include_str!("../skills/agent-bus/SKILL.md");

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Harness {
    Claude,
    Antigravity,
    Codex,
    OpenCode,
}

impl Harness {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Some(Self::Claude),
            "agy" | "antigravity" | "gemini" => Some(Self::Antigravity),
            "codex" => Some(Self::Codex),
            "opencode" => Some(Self::OpenCode),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Antigravity => "Antigravity (agy)",
            Self::Codex => "Codex",
            Self::OpenCode => "OpenCode",
        }
    }
}

pub fn run_setup(only: Option<Vec<Harness>>, dry_run: bool) -> Result<(), String> {
    let home = home_dir()?;
    let mcp_bin = resolve_mcp_bin(&home);
    let mcp_bin_str = mcp_bin.display().to_string();

    let targets: Vec<Harness> = match only {
        Some(list) if !list.is_empty() => list,
        _ => detect_installed_harnesses(&home),
    };

    if targets.is_empty() {
        println!(
            "No supported agent harnesses detected automatically (claude, agy, codex, opencode)."
        );
        println!(
            "Pass --only claude|antigravity|codex|opencode to configure a specific harness, or point any MCP client at:"
        );
        println!("  {mcp_bin_str}");
        return Ok(());
    }

    println!("agent-bus setup (mcp binary: {mcp_bin_str})");
    if dry_run {
        println!("  [dry-run mode: no files will be modified]");
    }

    for harness in targets {
        match harness {
            Harness::Claude => setup_claude(&home, &mcp_bin_str, dry_run)?,
            Harness::Antigravity => setup_antigravity(&home, &mcp_bin_str, dry_run)?,
            Harness::Codex => setup_codex(&home, &mcp_bin_str, dry_run)?,
            Harness::OpenCode => setup_opencode(&home, &mcp_bin_str, dry_run)?,
        }
    }

    println!("\nDone! Tips:");
    println!("  • Open the read-only live UI anytime:   agent-bus ui --open");
    println!("  • Launch Claude Code with live push:    claude --dangerously-load-development-channels server:agent-bus");
    println!("  • Already-open sessions need NO restart: use `agent-bus register`, `agent-bus send`, `agent-bus-wait`.");
    Ok(())
}

fn home_dir() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME environment variable not set".to_string())
}

fn resolve_mcp_bin(home: &Path) -> PathBuf {
    let preferred = home.join(".local/bin/agent-bus-mcp");
    if preferred.exists() {
        return preferred;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("agent-bus-mcp");
            if sibling.exists() {
                return sibling;
            }
        }
        return fs::canonicalize(&exe).unwrap_or(exe);
    }
    preferred
}

fn command_exists(name: &str) -> bool {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return true;
            }
        }
    }
    false
}

fn detect_installed_harnesses(home: &Path) -> Vec<Harness> {
    let mut found = Vec::new();
    if home.join(".claude").exists()
        || home.join(".local/bin/claude").exists()
        || command_exists("claude")
    {
        found.push(Harness::Claude);
    }
    if home.join(".gemini").exists()
        || home.join(".local/bin/agy").exists()
        || command_exists("agy")
    {
        found.push(Harness::Antigravity);
    }
    if home.join(".codex").exists() || command_exists("codex") {
        found.push(Harness::Codex);
    }
    if home.join(".config/opencode").exists()
        || home.join(".opencode").exists()
        || command_exists("opencode")
    {
        found.push(Harness::OpenCode);
    }
    found
}

fn install_skill(skill_path: &Path, dry_run: bool) -> Result<(), String> {
    if dry_run {
        println!("  [dry-run] write skill {}", skill_path.display());
        return Ok(());
    }
    if let Some(parent) = skill_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create skill dir {}: {e}", parent.display()))?;
    }
    fs::write(skill_path, SHARED_SKILL_MD)
        .map_err(|e| format!("write skill {}: {e}", skill_path.display()))?;
    Ok(())
}

fn setup_claude(home: &Path, mcp_bin: &str, dry_run: bool) -> Result<(), String> {
    println!("\n[{}]", Harness::Claude.label());
    let claude_bin = if home.join(".local/bin/claude").exists() {
        home.join(".local/bin/claude")
            .display()
            .to_string()
    } else {
        "claude".to_string()
    };

    if dry_run {
        println!(
            "  [dry-run] {claude_bin} mcp add --scope user --transport stdio agent-bus -- {mcp_bin} --client claude-code"
        );
    } else if command_exists("claude") || home.join(".local/bin/claude").exists() {
        // Remove any prior registration silently so `add` is idempotent.
        let _ = Command::new(&claude_bin)
            .args(["mcp", "remove", "agent-bus", "-s", "user"])
            .output();
        let out = Command::new(&claude_bin)
            .args([
                "mcp",
                "add",
                "--scope",
                "user",
                "--transport",
                "stdio",
                "agent-bus",
                "--",
                mcp_bin,
                "--client",
                "claude-code",
            ])
            .output()
            .map_err(|e| format!("run claude mcp add: {e}"))?;
        if out.status.success() {
            println!("  ✔ Registered user-scope MCP server `agent-bus`");
        } else {
            let err = String::from_utf8_lossy(&out.stderr);
            println!("  ! claude mcp add returned {}: {}", out.status, err.trim());
        }
    } else {
        println!("  ! `claude` CLI not found on PATH; skipping `claude mcp add`");
    }

    let skill_path = home.join(".claude/skills/agent-bus/SKILL.md");
    install_skill(&skill_path, dry_run)?;
    println!("  ✔ Installed skill: {}", skill_path.display());
    Ok(())
}

fn setup_antigravity(home: &Path, mcp_bin: &str, dry_run: bool) -> Result<(), String> {
    println!("\n[{}]", Harness::Antigravity.label());
    let cfg_path = home.join(".gemini/config/mcp_config.json");
    if dry_run {
        println!("  [dry-run] update {}", cfg_path.display());
    } else {
        if let Some(parent) = cfg_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let mut root = read_json_object_or_empty(&cfg_path)?;
        let servers = root
            .entry("mcpServers".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !servers.is_object() {
            *servers = Value::Object(Map::new());
        }
        servers.as_object_mut().unwrap().insert(
            "agent-bus".to_string(),
            json!({
                "command": mcp_bin,
                "args": ["--client", "antigravity", "--no-channel"]
            }),
        );
        let formatted = serde_json::to_string_pretty(&Value::Object(root))
            .map_err(|e| format!("encode mcp_config.json: {e}"))?;
        fs::write(&cfg_path, format!("{formatted}\n"))
            .map_err(|e| format!("write {}: {e}", cfg_path.display()))?;
        println!("  ✔ Updated MCP config: {}", cfg_path.display());
    }

    let skill_path = home.join(".gemini/config/skills/agent-bus/SKILL.md");
    install_skill(&skill_path, dry_run)?;
    println!("  ✔ Installed skill: {}", skill_path.display());
    Ok(())
}

fn setup_codex(home: &Path, mcp_bin: &str, dry_run: bool) -> Result<(), String> {
    println!("\n[{}]", Harness::Codex.label());
    let cfg_path = home.join(".codex/config.toml");
    let block = format!(
        "\n[mcp_servers.agent-bus]\ncommand = \"{mcp_bin}\"\nargs = [\"--client\", \"codex\", \"--no-channel\"]\n"
    );

    if dry_run {
        println!("  [dry-run] ensure [mcp_servers.agent-bus] in {}", cfg_path.display());
    } else {
        if let Some(parent) = cfg_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let existing = fs::read_to_string(&cfg_path).unwrap_or_default();
        if existing.contains("[mcp_servers.agent-bus]") || existing.contains("[mcp_servers.\"agent-bus\"]") {
            println!("  ✔ MCP server already present in {}", cfg_path.display());
        } else {
            let mut updated = existing;
            if !updated.is_empty() && !updated.ends_with('\n') {
                updated.push('\n');
            }
            updated.push_str(&block);
            fs::write(&cfg_path, updated)
                .map_err(|e| format!("write {}: {e}", cfg_path.display()))?;
            println!("  ✔ Added [mcp_servers.agent-bus] to {}", cfg_path.display());
        }
    }

    let skill_path = home.join(".codex/skills/agent-bus/SKILL.md");
    install_skill(&skill_path, dry_run)?;
    println!("  ✔ Installed skill: {}", skill_path.display());
    Ok(())
}

fn setup_opencode(home: &Path, mcp_bin: &str, dry_run: bool) -> Result<(), String> {
    println!("\n[{}]", Harness::OpenCode.label());
    let cfg_path = home.join(".config/opencode/opencode.json");
    if dry_run {
        println!("  [dry-run] update {}", cfg_path.display());
    } else {
        if let Some(parent) = cfg_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let mut root = read_json_object_or_empty(&cfg_path)?;
        if !root.contains_key("$schema") {
            root.insert(
                "$schema".to_string(),
                Value::String("https://opencode.ai/config.json".to_string()),
            );
        }
        let mcp = root
            .entry("mcp".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !mcp.is_object() {
            *mcp = Value::Object(Map::new());
        }
        mcp.as_object_mut().unwrap().insert(
            "agent-bus".to_string(),
            json!({
                "type": "local",
                "enabled": true,
                "command": [mcp_bin, "--client", "opencode", "--no-channel"]
            }),
        );
        let formatted = serde_json::to_string_pretty(&Value::Object(root))
            .map_err(|e| format!("encode opencode.json: {e}"))?;
        fs::write(&cfg_path, format!("{formatted}\n"))
            .map_err(|e| format!("write {}: {e}", cfg_path.display()))?;
        println!("  ✔ Updated MCP config: {}", cfg_path.display());
    }

    let skill_path = home.join(".config/opencode/skills/agent-bus/SKILL.md");
    install_skill(&skill_path, dry_run)?;
    println!("  ✔ Installed skill: {}", skill_path.display());
    Ok(())
}

fn read_json_object_or_empty(path: &Path) -> Result<Map<String, Value>, String> {
    if !path.exists() {
        return Ok(Map::new());
    }
    let raw = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(Map::new());
    }
    let val: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("parse JSON in {}: {e}", path.display()))?;
    val.as_object()
        .cloned()
        .ok_or_else(|| format!("expected top-level JSON object in {}", path.display()))
}
