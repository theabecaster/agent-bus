use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

const SHARED_SKILL_MD: &str = include_str!("../skills/agent-bus/SKILL.md");

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Harness {
    Claude,
    Antigravity,
    Codex,
    OpenCode,
}

impl Harness {
    pub const ALL: [Harness; 4] = [
        Harness::Claude,
        Harness::Antigravity,
        Harness::Codex,
        Harness::OpenCode,
    ];

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Some(Self::Claude),
            "agy" | "antigravity" | "gemini" => Some(Self::Antigravity),
            "codex" => Some(Self::Codex),
            "opencode" => Some(Self::OpenCode),
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Antigravity => "antigravity",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Antigravity => "Antigravity",
            Self::Codex => "Codex",
            Self::OpenCode => "OpenCode",
        }
    }

    pub fn mode_badge(self) -> &'static str {
        match self {
            Self::Claude => "Live Push",
            Self::Antigravity | Self::Codex | Self::OpenCode => "Reactive",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HarnessStatus {
    pub id: String,
    pub name: String,
    pub mode: String,
    pub detected: bool,
    pub mcp_configured: bool,
    pub skill_installed: bool,
    pub ready: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SystemStatus {
    pub binaries_ready: bool,
    pub bin_dir: String,
    pub harnesses: Vec<HarnessStatus>,
    pub any_ready: bool,
    pub all_detected_ready: bool,
}

pub fn inspect_system() -> Result<SystemStatus, String> {
    let home = home_dir()?;
    let bin_dir = home.join(".local/bin");
    let binaries_ready = bin_dir.join("agent-bus").exists()
        && bin_dir.join("agent-bus-mcp").exists()
        && bin_dir.join("agent-bus-wait").exists();

    let mut harnesses = Vec::with_capacity(4);
    for h in Harness::ALL {
        let detected = is_harness_detected(&home, h);
        let mcp_configured = is_mcp_configured(&home, h);
        let skill_installed = skill_path_for(&home, h).exists();
        let ready = mcp_configured && skill_installed;
        harnesses.push(HarnessStatus {
            id: h.id().to_string(),
            name: h.label().to_string(),
            mode: h.mode_badge().to_string(),
            detected,
            mcp_configured,
            skill_installed,
            ready,
        });
    }

    let any_ready = harnesses.iter().any(|h| h.ready);
    let detected_count = harnesses.iter().filter(|h| h.detected).count();
    let all_detected_ready =
        binaries_ready && detected_count > 0 && harnesses.iter().filter(|h| h.detected).all(|h| h.ready);

    Ok(SystemStatus {
        binaries_ready,
        bin_dir: bin_dir.display().to_string(),
        harnesses,
        any_ready,
        all_detected_ready,
    })
}

/// Ensure `~/.local/bin/agent-bus` and its symlinks exist (self-installing from current_exe if needed).
pub fn ensure_installed_binaries() -> Result<PathBuf, String> {
    let home = home_dir()?;
    let bin_dir = home.join(".local/bin");
    fs::create_dir_all(&bin_dir)
        .map_err(|e| format!("create {}: {e}", bin_dir.display()))?;

    let target_bin = bin_dir.join("agent-bus");
    if let Ok(exe_raw) = std::env::current_exe() {
        let exe = fs::canonicalize(&exe_raw).unwrap_or(exe_raw);
        let target_canon = fs::canonicalize(&target_bin).ok();
        let inside_macos_app = exe.to_string_lossy().contains(".app/Contents/MacOS/");
        if target_canon.as_deref() != Some(exe.as_path()) {
            if inside_macos_app {
                // Keep macOS Developer ID bundle signature valid by symlinking into the .app bundle
                // instead of copying the Info.plist-bound Mach-O binary out of Contents/MacOS.
                if fs::symlink_metadata(&target_bin).is_ok() {
                    let _ = fs::remove_file(&target_bin);
                }
                symlink(&exe, &target_bin)
                    .map_err(|e| format!("symlink {} -> {}: {e}", target_bin.display(), exe.display()))?;
            } else {
                // Copy atomically via temp file in the same directory to avoid ETXTBSY.
                let tmp = bin_dir.join(format!(".agent-bus.tmp.{}", std::process::id()));
                fs::copy(&exe, &tmp)
                    .map_err(|e| format!("copy binary to {}: {e}", tmp.display()))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755));
                }
                fs::rename(&tmp, &target_bin)
                    .map_err(|e| format!("install {}: {e}", target_bin.display()))?;
            }
        }
    }

    for link_name in ["agent-bus-mcp", "agent-bus-wait", "agent-bus-ui"] {
        let link_path = bin_dir.join(link_name);
        if fs::symlink_metadata(&link_path).is_ok() {
            let _ = fs::remove_file(&link_path);
        }
        symlink(&target_bin, &link_path)
            .map_err(|e| format!("symlink {}: {e}", link_path.display()))?;
    }

    Ok(bin_dir.join("agent-bus-mcp"))
}

pub fn install_harnesses_api(targets: Option<Vec<Harness>>) -> Result<SystemStatus, String> {
    let home = home_dir()?;
    let mcp_bin = ensure_installed_binaries()?;
    let mcp_bin_str = mcp_bin.display().to_string();

    let list: Vec<Harness> = match targets {
        Some(v) if !v.is_empty() => v,
        _ => {
            let detected = detect_installed_harnesses(&home);
            if detected.is_empty() {
                Vec::new()
            } else {
                detected
            }
        }
    };

    for h in list {
        install_one(&home, h, &mcp_bin_str, false, true)?;
    }

    inspect_system()
}

pub fn uninstall_harness_api(harness: Harness) -> Result<SystemStatus, String> {
    let home = home_dir()?;
    match harness {
        Harness::Claude => {
            let claude_bin = resolve_claude_bin(&home);
            if command_exists("claude") || home.join(".local/bin/claude").exists() {
                let _ = Command::new(&claude_bin)
                    .args(["mcp", "remove", "agent-bus", "-s", "user"])
                    .output();
            }
        }
        Harness::Antigravity => {
            let cfg_path = home.join(".gemini/config/mcp_config.json");
            if cfg_path.exists() {
                if let Ok(mut root) = read_json_object_or_empty(&cfg_path) {
                    if let Some(servers) = root.get_mut("mcpServers").and_then(|v| v.as_object_mut()) {
                        servers.remove("agent-bus");
                    }
                    if let Ok(formatted) = serde_json::to_string_pretty(&Value::Object(root)) {
                        let _ = fs::write(&cfg_path, format!("{formatted}\n"));
                    }
                }
            }
        }
        Harness::Codex => {
            let cfg_path = home.join(".codex/config.toml");
            if let Ok(raw) = fs::read_to_string(&cfg_path) {
                let cleaned = remove_toml_section(&raw, "mcp_servers.agent-bus");
                let _ = fs::write(&cfg_path, cleaned);
            }
        }
        Harness::OpenCode => {
            let cfg_path = home.join(".config/opencode/opencode.json");
            if cfg_path.exists() {
                if let Ok(mut root) = read_json_object_or_empty(&cfg_path) {
                    if let Some(mcp) = root.get_mut("mcp").and_then(|v| v.as_object_mut()) {
                        mcp.remove("agent-bus");
                    }
                    if let Ok(formatted) = serde_json::to_string_pretty(&Value::Object(root)) {
                        let _ = fs::write(&cfg_path, format!("{formatted}\n"));
                    }
                }
            }
        }
    }

    let skill_file = skill_path_for(&home, harness);
    if let Some(dir) = skill_file.parent() {
        let _ = fs::remove_dir_all(dir);
    }

    inspect_system()
}

pub fn run_setup(only: Option<Vec<Harness>>, dry_run: bool) -> Result<(), String> {
    let home = home_dir()?;
    let mcp_bin = if dry_run {
        resolve_mcp_bin(&home)
    } else {
        ensure_installed_binaries()?
    };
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
            "Pass --only claude|antigravity|codex|opencode to configure a specific harness, or open `agent-bus ui --open`."
        );
        return Ok(());
    }

    println!("agent-bus setup (mcp binary: {mcp_bin_str})");
    if dry_run {
        println!("  [dry-run mode: no files will be modified]");
    }

    for harness in targets {
        install_one(&home, harness, &mcp_bin_str, dry_run, false)?;
    }

    println!("\nDone! Open the UI anytime: agent-bus");
    Ok(())
}

fn install_one(
    home: &Path,
    harness: Harness,
    mcp_bin_str: &str,
    dry_run: bool,
    quiet: bool,
) -> Result<(), String> {
    match harness {
        Harness::Claude => setup_claude(home, mcp_bin_str, dry_run, quiet),
        Harness::Antigravity => setup_antigravity(home, mcp_bin_str, dry_run, quiet),
        Harness::Codex => setup_codex(home, mcp_bin_str, dry_run, quiet),
        Harness::OpenCode => setup_opencode(home, mcp_bin_str, dry_run, quiet),
    }
}

fn home_dir() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME environment variable not set".to_string())
}

fn resolve_claude_bin(home: &Path) -> String {
    for candidate in [
        home.join(".local/bin/claude"),
        PathBuf::from("/opt/homebrew/bin/claude"),
        PathBuf::from("/usr/local/bin/claude"),
    ] {
        if candidate.is_file() {
            return candidate.display().to_string();
        }
    }
    "claude".to_string()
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
            if dir.join(name).is_file() {
                return true;
            }
        }
    }
    if let Ok(home) = home_dir() {
        for dir in [
            home.join(".local/bin"),
            home.join(".opencode/bin"),
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/local/bin"),
        ] {
            if dir.join(name).is_file() {
                return true;
            }
        }
    }
    false
}

fn is_harness_detected(home: &Path, harness: Harness) -> bool {
    match harness {
        Harness::Claude => {
            home.join(".claude").exists()
                || home.join(".local/bin/claude").exists()
                || command_exists("claude")
        }
        Harness::Antigravity => {
            home.join(".gemini").exists()
                || home.join(".local/bin/agy").exists()
                || command_exists("agy")
        }
        Harness::Codex => home.join(".codex").exists() || command_exists("codex"),
        Harness::OpenCode => {
            home.join(".config/opencode").exists()
                || home.join(".opencode").exists()
                || command_exists("opencode")
        }
    }
}

fn skill_path_for(home: &Path, harness: Harness) -> PathBuf {
    match harness {
        Harness::Claude => home.join(".claude/skills/agent-bus/SKILL.md"),
        Harness::Antigravity => home.join(".gemini/config/skills/agent-bus/SKILL.md"),
        Harness::Codex => home.join(".codex/skills/agent-bus/SKILL.md"),
        Harness::OpenCode => home.join(".config/opencode/skills/agent-bus/SKILL.md"),
    }
}

fn is_mcp_configured(home: &Path, harness: Harness) -> bool {
    match harness {
        Harness::Claude => {
            let p = home.join(".claude.json");
            fs::read_to_string(p)
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v.get("mcpServers").and_then(|m| m.get("agent-bus")).cloned())
                .is_some()
        }
        Harness::Antigravity => {
            let p = home.join(".gemini/config/mcp_config.json");
            fs::read_to_string(p)
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v.get("mcpServers").and_then(|m| m.get("agent-bus")).cloned())
                .is_some()
        }
        Harness::Codex => {
            let p = home.join(".codex/config.toml");
            fs::read_to_string(p)
                .map(|s| {
                    s.contains("[mcp_servers.agent-bus]")
                        || s.contains("[mcp_servers.\"agent-bus\"]")
                })
                .unwrap_or(false)
        }
        Harness::OpenCode => {
            let p = home.join(".config/opencode/opencode.json");
            fs::read_to_string(p)
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v.get("mcp").and_then(|m| m.get("agent-bus")).cloned())
                .is_some()
        }
    }
}

fn detect_installed_harnesses(home: &Path) -> Vec<Harness> {
    Harness::ALL
        .into_iter()
        .filter(|&h| is_harness_detected(home, h))
        .collect()
}

fn install_skill(skill_path: &Path, dry_run: bool) -> Result<(), String> {
    if dry_run {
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

fn setup_claude(home: &Path, mcp_bin: &str, dry_run: bool, quiet: bool) -> Result<(), String> {
    if !quiet {
        println!("\n[{}]", Harness::Claude.label());
    }
    let claude_bin = resolve_claude_bin(home);

    if dry_run {
        if !quiet {
            println!(
                "  [dry-run] {claude_bin} mcp add --scope user --transport stdio agent-bus -- {mcp_bin} --client claude-code"
            );
        }
    } else if command_exists("claude") || home.join(".local/bin/claude").exists() {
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
        if !quiet {
            if out.status.success() {
                println!("  ✔ Registered user-scope MCP server `agent-bus`");
            } else {
                let err = String::from_utf8_lossy(&out.stderr);
                println!("  ! claude mcp add returned {}: {}", out.status, err.trim());
            }
        }
    }

    let skill_path = skill_path_for(home, Harness::Claude);
    install_skill(&skill_path, dry_run)?;
    if !quiet {
        println!("  ✔ Installed skill: {}", skill_path.display());
    }
    Ok(())
}

fn setup_antigravity(home: &Path, mcp_bin: &str, dry_run: bool, quiet: bool) -> Result<(), String> {
    if !quiet {
        println!("\n[{}]", Harness::Antigravity.label());
    }
    let cfg_path = home.join(".gemini/config/mcp_config.json");
    if !dry_run {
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
        if !quiet {
            println!("  ✔ Updated MCP config: {}", cfg_path.display());
        }
    }

    let skill_path = skill_path_for(home, Harness::Antigravity);
    install_skill(&skill_path, dry_run)?;
    if !quiet {
        println!("  ✔ Installed skill: {}", skill_path.display());
    }
    Ok(())
}

fn setup_codex(home: &Path, mcp_bin: &str, dry_run: bool, quiet: bool) -> Result<(), String> {
    if !quiet {
        println!("\n[{}]", Harness::Codex.label());
    }
    let cfg_path = home.join(".codex/config.toml");
    let block = format!(
        "\n[mcp_servers.agent-bus]\ncommand = \"{mcp_bin}\"\nargs = [\"--client\", \"codex\", \"--no-channel\"]\n"
    );

    if !dry_run {
        if let Some(parent) = cfg_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let existing = fs::read_to_string(&cfg_path).unwrap_or_default();
        if existing.contains("[mcp_servers.agent-bus]")
            || existing.contains("[mcp_servers.\"agent-bus\"]")
        {
            if !quiet {
                println!("  ✔ MCP server already present in {}", cfg_path.display());
            }
        } else {
            let mut updated = existing;
            if !updated.is_empty() && !updated.ends_with('\n') {
                updated.push('\n');
            }
            updated.push_str(&block);
            fs::write(&cfg_path, updated)
                .map_err(|e| format!("write {}: {e}", cfg_path.display()))?;
            if !quiet {
                println!("  ✔ Added [mcp_servers.agent-bus] to {}", cfg_path.display());
            }
        }
    }

    let skill_path = skill_path_for(home, Harness::Codex);
    install_skill(&skill_path, dry_run)?;
    if !quiet {
        println!("  ✔ Installed skill: {}", skill_path.display());
    }
    Ok(())
}

fn setup_opencode(home: &Path, mcp_bin: &str, dry_run: bool, quiet: bool) -> Result<(), String> {
    if !quiet {
        println!("\n[{}]", Harness::OpenCode.label());
    }
    let cfg_path = home.join(".config/opencode/opencode.json");
    if !dry_run {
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
        if !quiet {
            println!("  ✔ Updated MCP config: {}", cfg_path.display());
        }
    }

    let skill_path = skill_path_for(home, Harness::OpenCode);
    install_skill(&skill_path, dry_run)?;
    if !quiet {
        println!("  ✔ Installed skill: {}", skill_path.display());
    }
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

fn remove_toml_section(content: &str, section_name: &str) -> String {
    let header_a = format!("[{section_name}]");
    let header_b = format!("[mcp_servers.\"{}\"]", section_name.trim_start_matches("mcp_servers."));
    let mut out = String::with_capacity(content.len());
    let mut skipping = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if trimmed == header_a || trimmed == header_b {
                skipping = true;
                continue;
            } else {
                skipping = false;
            }
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}
