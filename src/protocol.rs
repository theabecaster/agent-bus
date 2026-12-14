use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Format epoch milliseconds as an ISO-8601 UTC string (YYYY-MM-DDTHH:MM:SS.sssZ)
/// without pulling in chrono/time crates.
pub fn format_iso8601_utc(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let t = secs as libc::time_t;
    unsafe {
        libc::gmtime_r(&t, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        millis
    )
}

/// Sanitize a metadata key for Claude Code `<channel>` attributes:
/// strictly `[a-zA-Z0-9_]`.
pub fn sanitize_meta_key(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for ch in key.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "meta".to_string()
    } else {
        out
    }
}

/// Normalize a file path or glob for advisory lease comparison.
pub fn normalize_lease_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "/" {
        return "/".to_string();
    }
    let mut s = trimmed.replace('\\', "/");
    while s.starts_with("./") {
        s = s[2..].to_string();
    }
    while s.contains("//") {
        s = s.replace("//", "/");
    }
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    s
}

/// Simple glob matcher supporting `*` (any chars except `/`), `**` (any chars including `/`),
/// and `?` (single char except `/`).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_match_inner(&p, &t)
}

fn glob_match_inner(p: &[char], t: &[char]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;
    let mut star_crosses_slash = false;

    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            let mut is_double = false;
            while pi + 1 < p.len() && p[pi + 1] == '*' {
                is_double = true;
                pi += 1;
            }
            // Handle `/**/` matching zero directories too.
            star_pi = Some(pi + 1);
            star_ti = ti;
            star_crosses_slash = is_double;
            pi += 1;
            if is_double && pi < p.len() && p[pi] == '/' && glob_match_inner(&p[pi + 1..], &t[ti..])
            {
                return true;
            }
        } else if pi < p.len() && (p[pi] == '?' && t[ti] != '/' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            if !star_crosses_slash && t[star_ti] == '/' {
                return false;
            }
            star_ti += 1;
            ti = star_ti;
            pi = sp;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn has_glob_chars(s: &str) -> bool {
    s.contains('*') || s.contains('?')
}

fn static_prefix(pattern: &str) -> &str {
    let idx = pattern
        .find(|c| c == '*' || c == '?')
        .unwrap_or(pattern.len());
    let prefix = &pattern[..idx];
    if let Some(slash) = prefix.rfind('/') {
        &prefix[..slash]
    } else if idx == pattern.len() {
        prefix
    } else {
        ""
    }
}

fn is_path_prefix(parent: &str, child: &str) -> bool {
    if parent == child {
        return true;
    }
    if parent == "/" {
        return child.starts_with('/');
    }
    child.starts_with(parent) && child.as_bytes().get(parent.len()) == Some(&b'/')
}

/// Returns true if two normalized lease paths/globs could cover any common file.
pub fn paths_overlap(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let a_glob = has_glob_chars(a);
    let b_glob = has_glob_chars(b);

    match (a_glob, b_glob) {
        (false, false) => is_path_prefix(a, b) || is_path_prefix(b, a),
        (true, false) => {
            if glob_match(a, b) {
                return true;
            }
            // If `b` is a directory and `a` is a glob inside it (e.g. `b = src`, `a = src/*.rs`).
            let ap = static_prefix(a);
            !ap.is_empty() && is_path_prefix(b, ap)
        }
        (false, true) => paths_overlap(b, a),
        (true, true) => {
            if glob_match(a, b) || glob_match(b, a) {
                return true;
            }
            let ap = static_prefix(a);
            let bp = static_prefix(b);
            if ap.is_empty() || bp.is_empty() {
                return true;
            }
            is_path_prefix(ap, bp) || is_path_prefix(bp, ap)
        }
    }
}

/// Extract `@handle` mentions from a message body without matching email addresses.
pub fn extract_mentions(body: &str) -> Vec<String> {
    let bytes = body.as_bytes();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let prev_ok = i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'_'
                    || bytes[i - 1] == b'.'
                    || bytes[i - 1] == b'-');
            if prev_ok && i + 1 < bytes.len() && bytes[i + 1].is_ascii_alphanumeric() {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric()
                        || bytes[end] == b'_'
                        || bytes[end] == b'-')
                    && end - start < 32
                {
                    end += 1;
                }
                let handle = &body[start..end];
                if !out.iter().any(|h| h.eq_ignore_ascii_case(handle)) {
                    out.push(handle.to_string());
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out
}

pub fn merge_mentions(body: &str, explicit: &[String]) -> Vec<String> {
    let mut out = extract_mentions(body);
    for m in explicit {
        let clean = m.trim().trim_start_matches('@');
        if !clean.is_empty() && !out.iter().any(|h| h.eq_ignore_ascii_case(clean)) {
            out.push(clean.to_string());
        }
    }
    out
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChannelSummary {
    pub name: String,
    pub members: Vec<String>,
    pub message_count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message_ms: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentInfo {
    pub name: String,
    pub client: String,
    pub channels: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub status: String,
    pub connected_count: i64,
    pub last_seen_ms: i64,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadReceipt {
    pub agent: String,
    pub read_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    pub id: i64,
    pub channel: String,
    pub sender: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipient: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub body: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub meta: BTreeMap<String, String>,
    pub created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_by: Vec<ReadReceipt>,
}

impl Message {
    pub fn matches_subscriber(
        &self,
        agent: &str,
        channels: &[String],
        include_self: bool,
    ) -> bool {
        if !include_self && !agent.is_empty() && self.sender == agent {
            return false;
        }
        if channels.iter().any(|c| c == "*") {
            return true;
        }
        if let Some(ref recipient) = self.recipient {
            return !agent.is_empty() && recipient == agent;
        }
        if !agent.is_empty()
            && self
                .mentions
                .iter()
                .any(|m| m.eq_ignore_ascii_case(agent))
        {
            return true;
        }
        channels.iter().any(|c| c == &self.channel)
    }

    pub fn to_claude_channel_notification_for(&self, subscriber_agent: &str) -> serde_json::Value {
        let mut meta = serde_json::Map::new();
        meta.insert(
            "message_id".to_string(),
            serde_json::json!(self.id.to_string()),
        );
        meta.insert("channel".to_string(), serde_json::json!(self.channel));
        meta.insert("from".to_string(), serde_json::json!(self.sender));
        if let Some(ref to) = self.recipient {
            meta.insert("to".to_string(), serde_json::json!(to));
        }
        if let Some(ref thread_id) = self.thread_id {
            meta.insert("thread_id".to_string(), serde_json::json!(thread_id));
        }
        if !self.mentions.is_empty() {
            meta.insert(
                "mentions".to_string(),
                serde_json::json!(self.mentions.join(",")),
            );
            if !subscriber_agent.is_empty()
                && self
                    .mentions
                    .iter()
                    .any(|m| m.eq_ignore_ascii_case(subscriber_agent))
            {
                meta.insert("mentioned".to_string(), serde_json::json!("true"));
            }
        }
        meta.insert(
            "timestamp".to_string(),
            serde_json::json!(format_iso8601_utc(self.created_at_ms)),
        );
        for (k, v) in &self.meta {
            let safe_key = sanitize_meta_key(k);
            meta.entry(safe_key).or_insert_with(|| serde_json::json!(v));
        }

        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/claude/channel",
            "params": {
                "content": self.body,
                "meta": meta
            }
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reservation {
    pub id: i64,
    pub agent: String,
    pub path: String,
    pub exclusive: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LeaseConflict {
    pub requested_path: String,
    pub existing: Reservation,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReserveResult {
    pub granted: bool,
    pub reservations: Vec<Reservation>,
    pub conflicts: Vec<LeaseConflict>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StatusInfo {
    pub pid: u32,
    pub socket_path: String,
    pub db_path: String,
    pub online_agents: usize,
    pub total_agents: usize,
    pub live_subscribers: usize,
    pub total_messages: i64,
    pub latest_message_id: i64,
    pub active_reservations: usize,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum BrokerRequest {
    Ping,
    Status,
    Snapshot {
        #[serde(default)]
        limit: Option<usize>,
    },
    Stop,
    RegisterAgent {
        name: String,
        #[serde(default)]
        client: Option<String>,
        #[serde(default)]
        channels: Option<Vec<String>>,
        #[serde(default)]
        workspace: Option<String>,
    },
    ListAgents {
        #[serde(default)]
        include_offline: bool,
        #[serde(default = "default_true")]
        include_reservations: bool,
    },
    SendMessage {
        sender: String,
        #[serde(default)]
        recipient: Option<String>,
        #[serde(default)]
        channel: Option<String>,
        #[serde(default)]
        thread_id: Option<String>,
        body: String,
        #[serde(default)]
        mentions: Vec<String>,
        #[serde(default)]
        meta: BTreeMap<String, String>,
    },
    ReadHistory {
        #[serde(default)]
        channel: Option<String>,
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        thread_id: Option<String>,
        #[serde(default)]
        after_id: Option<i64>,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default)]
        reader_agent: Option<String>,
    },
    MarkRead {
        agent: String,
        #[serde(default)]
        message_ids: Vec<i64>,
        #[serde(default)]
        up_to_id: Option<i64>,
        #[serde(default)]
        channel: Option<String>,
    },
    ReserveFiles {
        agent: String,
        paths: Vec<String>,
        #[serde(default)]
        ttl_seconds: Option<i64>,
        #[serde(default = "default_true")]
        exclusive: bool,
        #[serde(default)]
        reason: Option<String>,
    },
    ReleaseFiles {
        agent: String,
        #[serde(default)]
        paths: Option<Vec<String>>,
    },
    Subscribe {
        agent: String,
        #[serde(default)]
        client: Option<String>,
        #[serde(default)]
        channels: Vec<String>,
        #[serde(default)]
        after_id: Option<i64>,
        #[serde(default)]
        one_shot: bool,
        #[serde(default)]
        include_self: bool,
        #[serde(default)]
        track_presence: bool,
        #[serde(default)]
        watch_state: bool,
    },
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BrokerResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl BrokerResponse {
    pub fn ok(result: serde_json::Value) -> Self {
        Self {
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            result: None,
            error: Some(msg.into()),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum BrokerEvent {
    Subscribed {
        after_id: i64,
        latest_message_id: i64,
    },
    Message {
        message: Message,
    },
    ReadReceipt {
        message_ids: Vec<i64>,
        agent: String,
        read_at_ms: i64,
    },
    StateChanged {
        reason: String,
    },
    Done,
    Error {
        error: String,
    },
}
