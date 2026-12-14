use crate::paths::chmod_0600;
use crate::protocol::{
    AgentInfo, ChannelSummary, LeaseConflict, Message, ReadReceipt, Reservation, ReserveResult,
    merge_mentions, normalize_lease_path, now_ms, paths_overlap,
};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self, String> {
        let conn = Connection::open(path).map_err(|e| format!("open sqlite db: {e}"))?;
        let _ = chmod_0600(path);

        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA busy_timeout = 5000;
            PRAGMA cache_size = -2000;
            PRAGMA wal_autocheckpoint = 200;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS agents (
                name TEXT PRIMARY KEY,
                client TEXT NOT NULL DEFAULT 'unknown',
                channels_json TEXT NOT NULL DEFAULT '[\"general\"]',
                workspace TEXT,
                status TEXT NOT NULL DEFAULT 'online',
                connected_count INTEGER NOT NULL DEFAULT 0,
                last_seen_ms INTEGER NOT NULL,
                created_at_ms INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                channel TEXT NOT NULL DEFAULT 'general',
                sender TEXT NOT NULL,
                recipient TEXT,
                thread_id TEXT,
                body TEXT NOT NULL,
                mentions_json TEXT NOT NULL DEFAULT '[]',
                meta_json TEXT NOT NULL DEFAULT '{}',
                created_at_ms INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_messages_channel_id
                ON messages(channel, id);
            CREATE INDEX IF NOT EXISTS idx_messages_recipient_id
                ON messages(recipient, id);
            CREATE INDEX IF NOT EXISTS idx_messages_thread_id
                ON messages(thread_id, id);

            CREATE TABLE IF NOT EXISTS reservations (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                agent TEXT NOT NULL,
                path TEXT NOT NULL,
                exclusive INTEGER NOT NULL DEFAULT 1,
                reason TEXT,
                created_at_ms INTEGER NOT NULL,
                expires_at_ms INTEGER NOT NULL,
                UNIQUE(agent, path)
            );

            CREATE INDEX IF NOT EXISTS idx_reservations_expires
                ON reservations(expires_at_ms);
            CREATE INDEX IF NOT EXISTS idx_reservations_agent
                ON reservations(agent);

            CREATE TABLE IF NOT EXISTS message_reads (
                message_id INTEGER NOT NULL,
                agent TEXT NOT NULL,
                read_at_ms INTEGER NOT NULL,
                PRIMARY KEY (message_id, agent),
                FOREIGN KEY (message_id) REFERENCES messages(id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_message_reads_msg
                ON message_reads(message_id);
            ",
        )
        .map_err(|e| format!("init sqlite schema: {e}"))?;

        // Forward-compatible migration for DBs created before `mentions_json`.
        let _ = conn.execute(
            "ALTER TABLE messages ADD COLUMN mentions_json TEXT NOT NULL DEFAULT '[]'",
            [],
        );

        // Ensure WAL/SHM sidecar files also stay 0600.
        if let Some(s) = path.to_str() {
            let _ = chmod_0600(Path::new(&format!("{s}-wal")));
            let _ = chmod_0600(Path::new(&format!("{s}-shm")));
        }

        // On fresh broker boot, reset stale connected_count from any prior broker crash.
        conn.execute(
            "UPDATE agents SET connected_count = 0 WHERE connected_count > 0",
            [],
        )
        .map_err(|e| format!("reset agent presence: {e}"))?;

        Ok(Self { conn })
    }

    pub fn register_agent(
        &mut self,
        name: &str,
        client: Option<&str>,
        channels: Option<&[String]>,
        workspace: Option<&str>,
    ) -> Result<AgentInfo, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("agent name must not be empty".to_string());
        }
        let now = now_ms();
        let norm_channels = normalize_channels(channels);
        let channels_json =
            serde_json::to_string(&norm_channels).map_err(|e| format!("encode channels: {e}"))?;
        let client_str = client.unwrap_or("unknown");

        self.conn
            .execute(
                "
                INSERT INTO agents (name, client, channels_json, workspace, status, connected_count, last_seen_ms, created_at_ms)
                VALUES (?1, ?2, ?3, ?4, 'online', 0, ?5, ?5)
                ON CONFLICT(name) DO UPDATE SET
                    client = CASE WHEN ?2 != 'unknown' THEN ?2 ELSE agents.client END,
                    channels_json = ?3,
                    workspace = COALESCE(?4, agents.workspace),
                    status = 'online',
                    last_seen_ms = ?5
                ",
                params![name, client_str, channels_json, workspace, now],
            )
            .map_err(|e| format!("register agent: {e}"))?;

        self.get_agent(name)?
            .ok_or_else(|| "registered agent disappeared".to_string())
    }

    pub fn agent_connect(
        &mut self,
        name: &str,
        client: Option<&str>,
        channels: &[String],
    ) -> Result<(), String> {
        if name.trim().is_empty() {
            return Ok(());
        }
        let now = now_ms();
        let norm_channels = normalize_channels(Some(channels));
        let channels_json =
            serde_json::to_string(&norm_channels).map_err(|e| format!("encode channels: {e}"))?;
        let client_str = client.unwrap_or("unknown");

        self.conn
            .execute(
                "
                INSERT INTO agents (name, client, channels_json, workspace, status, connected_count, last_seen_ms, created_at_ms)
                VALUES (?1, ?2, ?3, NULL, 'online', 1, ?4, ?4)
                ON CONFLICT(name) DO UPDATE SET
                    client = CASE WHEN ?2 != 'unknown' THEN ?2 ELSE agents.client END,
                    channels_json = ?3,
                    status = 'online',
                    connected_count = agents.connected_count + 1,
                    last_seen_ms = ?4
                ",
                params![name, client_str, channels_json, now],
            )
            .map_err(|e| format!("agent_connect: {e}"))?;
        Ok(())
    }

    pub fn agent_disconnect(&mut self, name: &str) -> Result<(), String> {
        if name.trim().is_empty() {
            return Ok(());
        }
        let now = now_ms();
        self.conn
            .execute(
                "
                UPDATE agents
                SET connected_count = MAX(0, connected_count - 1),
                    status = CASE WHEN connected_count <= 1 THEN 'offline' ELSE 'online' END,
                    last_seen_ms = ?2
                WHERE name = ?1
                ",
                params![name, now],
            )
            .map_err(|e| format!("agent_disconnect: {e}"))?;
        Ok(())
    }

    pub fn touch_agent(&mut self, name: &str) {
        if name.trim().is_empty() {
            return;
        }
        let now = now_ms();
        let _ = self.conn.execute(
            "UPDATE agents SET status = 'online', last_seen_ms = ?2 WHERE name = ?1",
            params![name, now],
        );
    }

    pub fn get_agent(&self, name: &str) -> Result<Option<AgentInfo>, String> {
        self.conn
            .query_row(
                "SELECT name, client, channels_json, workspace, status, connected_count, last_seen_ms, created_at_ms
                 FROM agents WHERE name = ?1",
                params![name],
                row_to_agent,
            )
            .optional()
            .map_err(|e| format!("get_agent: {e}"))
    }

    pub fn list_agents(&self, include_offline: bool) -> Result<Vec<AgentInfo>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT name, client, channels_json, workspace, status, connected_count, last_seen_ms, created_at_ms
                 FROM agents ORDER BY last_seen_ms DESC",
            )
            .map_err(|e| format!("prepare list_agents: {e}"))?;
        let rows = stmt
            .query_map([], row_to_agent)
            .map_err(|e| format!("query list_agents: {e}"))?;
        let mut out = Vec::new();
        for row in rows {
            let ag = row.map_err(|e| format!("row list_agents: {e}"))?;
            if include_offline || ag.status == "online" {
                out.push(ag);
            }
        }
        out.sort_by(|a, b| {
            let ao = a.status == "online";
            let bo = b.status == "online";
            bo.cmp(&ao).then_with(|| b.last_seen_ms.cmp(&a.last_seen_ms))
        });
        Ok(out)
    }

    pub fn list_channels(&self) -> Result<Vec<ChannelSummary>, String> {
        let mut map: BTreeMap<String, (BTreeSet<String>, i64, Option<i64>)> = BTreeMap::new();
        map.entry("general".to_string())
            .or_insert_with(|| (BTreeSet::new(), 0, None));

        for ag in self.list_agents(true)? {
            for ch in ag.channels {
                if ch != "*" {
                    let entry = map
                        .entry(ch)
                        .or_insert_with(|| (BTreeSet::new(), 0, None));
                    entry.0.insert(ag.name.clone());
                }
            }
        }

        let mut stmt = self
            .conn
            .prepare(
                "SELECT channel, COUNT(*), MAX(created_at_ms)
                 FROM messages
                 WHERE recipient IS NULL
                 GROUP BY channel",
            )
            .map_err(|e| format!("prepare list_channels: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            })
            .map_err(|e| format!("query list_channels: {e}"))?;
        for row in rows {
            let (ch, count, last_ms) = row.map_err(|e| format!("row list_channels: {e}"))?;
            let entry = map
                .entry(ch)
                .or_insert_with(|| (BTreeSet::new(), 0, None));
            entry.1 = count;
            entry.2 = last_ms;
        }

        Ok(map
            .into_iter()
            .map(|(name, (members, message_count, last_message_ms))| ChannelSummary {
                name,
                members: members.into_iter().collect(),
                message_count,
                last_message_ms,
            })
            .collect())
    }

    pub fn insert_message(
        &mut self,
        sender: &str,
        recipient: Option<&str>,
        channel: Option<&str>,
        thread_id: Option<&str>,
        body: &str,
        explicit_mentions: &[String],
        meta: &BTreeMap<String, String>,
    ) -> Result<Message, String> {
        let sender = sender.trim();
        if sender.is_empty() {
            return Err("sender must not be empty".to_string());
        }
        let channel = channel
            .map(|c| c.trim())
            .filter(|c| !c.is_empty())
            .unwrap_or("general");
        let recipient = recipient.map(|r| r.trim()).filter(|r| !r.is_empty());
        let thread_id = thread_id.map(|t| t.trim()).filter(|t| !t.is_empty());
        let mentions = merge_mentions(body, explicit_mentions);
        let mentions_json =
            serde_json::to_string(&mentions).map_err(|e| format!("encode mentions: {e}"))?;
        let meta_json = serde_json::to_string(meta).map_err(|e| format!("encode meta: {e}"))?;
        let now = now_ms();

        self.conn
            .execute(
                "INSERT INTO messages (channel, sender, recipient, thread_id, body, mentions_json, meta_json, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![channel, sender, recipient, thread_id, body, mentions_json, meta_json, now],
            )
            .map_err(|e| format!("insert message: {e}"))?;

        let id = self.conn.last_insert_rowid();
        self.touch_agent(sender);

        Ok(Message {
            id,
            channel: channel.to_string(),
            sender: sender.to_string(),
            recipient: recipient.map(|s| s.to_string()),
            thread_id: thread_id.map(|s| s.to_string()),
            body: body.to_string(),
            mentions,
            meta: meta.clone(),
            created_at_ms: now,
            read_by: Vec::new(),
        })
    }

    pub fn mark_messages_read(
        &mut self,
        agent: &str,
        message_ids: &[i64],
    ) -> Result<(Vec<i64>, i64), String> {
        let agent = agent.trim();
        if agent.is_empty() || message_ids.is_empty() {
            return Ok((Vec::new(), now_ms()));
        }
        let now = now_ms();
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("begin mark_read tx: {e}"))?;
        let mut newly_marked = Vec::new();
        for &mid in message_ids {
            let changed = tx
                .execute(
                    "INSERT OR IGNORE INTO message_reads (message_id, agent, read_at_ms)
                     SELECT id, ?2, ?3 FROM messages WHERE id = ?1 AND sender != ?2",
                    params![mid, agent, now],
                )
                .map_err(|e| format!("insert message_read: {e}"))?;
            if changed > 0 {
                newly_marked.push(mid);
            }
        }
        tx.commit().map_err(|e| format!("commit mark_read tx: {e}"))?;
        self.touch_agent(agent);
        Ok((newly_marked, now))
    }

    pub fn mark_read_up_to(
        &mut self,
        agent: &str,
        up_to_id: i64,
        channel: Option<&str>,
    ) -> Result<(Vec<i64>, i64), String> {
        let agent = agent.trim();
        if agent.is_empty() || up_to_id <= 0 {
            return Ok((Vec::new(), now_ms()));
        }
        let ids: Vec<i64> = if let Some(ch) =
            channel.map(str::trim).filter(|s| !s.is_empty() && *s != "*")
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT m.id FROM messages m
                     WHERE m.id <= ?1 AND m.sender != ?2 AND (m.channel = ?3 OR m.recipient = ?2)
                       AND NOT EXISTS (SELECT 1 FROM message_reads r WHERE r.message_id = m.id AND r.agent = ?2)",
                )
                .map_err(|e| format!("prepare mark_read_up_to ch: {e}"))?;
            let rows = stmt
                .query_map(params![up_to_id, agent, ch], |r| r.get::<_, i64>(0))
                .map_err(|e| format!("query mark_read_up_to ch: {e}"))?;
            rows.filter_map(Result::ok).collect()
        } else {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT m.id FROM messages m
                     WHERE m.id <= ?1 AND m.sender != ?2
                       AND NOT EXISTS (SELECT 1 FROM message_reads r WHERE r.message_id = m.id AND r.agent = ?2)",
                )
                .map_err(|e| format!("prepare mark_read_up_to: {e}"))?;
            let rows = stmt
                .query_map(params![up_to_id, agent], |r| r.get::<_, i64>(0))
                .map_err(|e| format!("query mark_read_up_to: {e}"))?;
            rows.filter_map(Result::ok).collect()
        };
        self.mark_messages_read(agent, &ids)
    }

    pub fn attach_read_receipts(&self, messages: &mut [Message]) -> Result<(), String> {
        if messages.is_empty() {
            return Ok(());
        }
        let min_id = messages.iter().map(|m| m.id).min().unwrap_or(0);
        let max_id = messages.iter().map(|m| m.id).max().unwrap_or(0);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT message_id, agent, read_at_ms
                 FROM message_reads
                 WHERE message_id BETWEEN ?1 AND ?2
                 ORDER BY read_at_ms ASC",
            )
            .map_err(|e| format!("prepare attach_read_receipts: {e}"))?;
        let rows = stmt
            .query_map(params![min_id, max_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    ReadReceipt {
                        agent: r.get(1)?,
                        read_at_ms: r.get(2)?,
                    },
                ))
            })
            .map_err(|e| format!("query attach_read_receipts: {e}"))?;

        let mut map: HashMap<i64, Vec<ReadReceipt>> = HashMap::new();
        for row in rows {
            let (mid, receipt) = row.map_err(|e| format!("row attach_read_receipts: {e}"))?;
            map.entry(mid).or_default().push(receipt);
        }
        for msg in messages.iter_mut() {
            if let Some(list) = map.remove(&msg.id) {
                msg.read_by = list;
            }
        }
        Ok(())
    }

    pub fn latest_message_id(&self) -> Result<i64, String> {
        self.conn
            .query_row("SELECT COALESCE(MAX(id), 0) FROM messages", [], |row| {
                row.get(0)
            })
            .map_err(|e| format!("latest_message_id: {e}"))
    }

    pub fn total_messages(&self) -> Result<i64, String> {
        self.conn
            .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
            .map_err(|e| format!("total_messages: {e}"))
    }

    pub fn read_history(
        &self,
        channel: Option<&str>,
        agent: Option<&str>,
        thread_id: Option<&str>,
        after_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<Message>, String> {
        let limit = limit.clamp(1, 1000) as i64;
        let mut clauses: Vec<String> = Vec::new();
        let mut values: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(ch) = channel.map(str::trim).filter(|s| !s.is_empty() && *s != "*") {
            clauses.push("channel = ?".to_string());
            values.push(rusqlite::types::Value::Text(ch.to_string()));
        }
        if let Some(ag) = agent.map(str::trim).filter(|s| !s.is_empty()) {
            clauses.push("(sender = ? OR recipient = ? OR recipient IS NULL)".to_string());
            values.push(rusqlite::types::Value::Text(ag.to_string()));
            values.push(rusqlite::types::Value::Text(ag.to_string()));
        }
        if let Some(th) = thread_id.map(str::trim).filter(|s| !s.is_empty()) {
            clauses.push("thread_id = ?".to_string());
            values.push(rusqlite::types::Value::Text(th.to_string()));
        }
        if let Some(after) = after_id {
            clauses.push("id > ?".to_string());
            values.push(rusqlite::types::Value::Integer(after));
        }

        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };

        // If `after_id` is provided, return oldest matching first (`id ASC`).
        // Otherwise return the most recent `limit` messages, then reverse into chronological order.
        let (sql, reverse) = if after_id.is_some() {
            (
                format!(
                    "SELECT id, channel, sender, recipient, thread_id, body, mentions_json, meta_json, created_at_ms
                     FROM messages {where_sql} ORDER BY id ASC LIMIT ?"
                ),
                false,
            )
        } else {
            (
                format!(
                    "SELECT id, channel, sender, recipient, thread_id, body, mentions_json, meta_json, created_at_ms
                     FROM messages {where_sql} ORDER BY id DESC LIMIT ?"
                ),
                true,
            )
        };
        values.push(rusqlite::types::Value::Integer(limit));

        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| format!("prepare read_history: {e}"))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(values), row_to_message)
            .map_err(|e| format!("query read_history: {e}"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| format!("row read_history: {e}"))?);
        }
        if reverse {
            out.reverse();
        }
        self.attach_read_receipts(&mut out)?;
        Ok(out)
    }

    pub fn messages_for_subscriber_after(
        &self,
        agent: &str,
        channels: &[String],
        after_id: i64,
        include_self: bool,
        limit: usize,
    ) -> Result<Vec<Message>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, channel, sender, recipient, thread_id, body, mentions_json, meta_json, created_at_ms
                 FROM messages WHERE id > ?1 ORDER BY id ASC",
            )
            .map_err(|e| format!("prepare replay: {e}"))?;
        let rows = stmt
            .query_map(params![after_id], row_to_message)
            .map_err(|e| format!("query replay: {e}"))?;
        let mut out = Vec::new();
        for row in rows {
            let msg = row.map_err(|e| format!("row replay: {e}"))?;
            if msg.matches_subscriber(agent, channels, include_self) {
                out.push(msg);
                if out.len() >= limit {
                    break;
                }
            }
        }
        self.attach_read_receipts(&mut out)?;
        Ok(out)
    }

    pub fn prune_expired_reservations(&mut self) -> Result<(), String> {
        let now = now_ms();
        self.conn
            .execute(
                "DELETE FROM reservations WHERE expires_at_ms <= ?1",
                params![now],
            )
            .map_err(|e| format!("prune reservations: {e}"))?;
        Ok(())
    }

    pub fn list_reservations(&mut self) -> Result<Vec<Reservation>, String> {
        self.prune_expired_reservations()?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, agent, path, exclusive, reason, created_at_ms, expires_at_ms
                 FROM reservations ORDER BY created_at_ms ASC",
            )
            .map_err(|e| format!("prepare list_reservations: {e}"))?;
        let rows = stmt
            .query_map([], row_to_reservation)
            .map_err(|e| format!("query list_reservations: {e}"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| format!("row list_reservations: {e}"))?);
        }
        Ok(out)
    }

    pub fn reserve_files(
        &mut self,
        agent: &str,
        paths: &[String],
        ttl_seconds: i64,
        exclusive: bool,
        reason: Option<&str>,
    ) -> Result<ReserveResult, String> {
        let agent = agent.trim();
        if agent.is_empty() {
            return Err("agent must not be empty".to_string());
        }
        if paths.is_empty() {
            return Err("paths must not be empty".to_string());
        }
        let ttl_seconds = ttl_seconds.clamp(5, 86_400);
        let now = now_ms();
        let expires_at = now + ttl_seconds * 1000;

        let normalized: Vec<String> = paths
            .iter()
            .map(|p| normalize_lease_path(p))
            .filter(|p| !p.is_empty())
            .collect();
        if normalized.is_empty() {
            return Err("paths must contain at least one non-empty path".to_string());
        }

        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("begin reserve tx: {e}"))?;

        tx.execute(
            "DELETE FROM reservations WHERE expires_at_ms <= ?1",
            params![now],
        )
        .map_err(|e| format!("prune in tx: {e}"))?;

        let existing: Vec<Reservation> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, agent, path, exclusive, reason, created_at_ms, expires_at_ms
                     FROM reservations WHERE agent != ?1",
                )
                .map_err(|e| format!("prepare conflict scan: {e}"))?;
            let rows = stmt
                .query_map(params![agent], row_to_reservation)
                .map_err(|e| format!("query conflict scan: {e}"))?;
            let mut list = Vec::new();
            for row in rows {
                list.push(row.map_err(|e| format!("row conflict scan: {e}"))?);
            }
            list
        };

        let mut conflicts = Vec::new();
        for req_path in &normalized {
            for res in &existing {
                if (exclusive || res.exclusive) && paths_overlap(req_path, &res.path) {
                    conflicts.push(LeaseConflict {
                        requested_path: req_path.clone(),
                        existing: res.clone(),
                    });
                }
            }
        }

        if !conflicts.is_empty() {
            tx.rollback().map_err(|e| format!("rollback reserve tx: {e}"))?;
            return Ok(ReserveResult {
                granted: false,
                reservations: Vec::new(),
                conflicts,
            });
        }

        for req_path in &normalized {
            tx.execute(
                "
                INSERT INTO reservations (agent, path, exclusive, reason, created_at_ms, expires_at_ms)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                ON CONFLICT(agent, path) DO UPDATE SET
                    exclusive = ?3,
                    reason = COALESCE(?4, reservations.reason),
                    expires_at_ms = ?6
                ",
                params![agent, req_path, if exclusive { 1 } else { 0 }, reason, now, expires_at],
            )
            .map_err(|e| format!("upsert reservation: {e}"))?;
        }

        let granted_rows: Vec<Reservation> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, agent, path, exclusive, reason, created_at_ms, expires_at_ms
                     FROM reservations WHERE agent = ?1 ORDER BY id ASC",
                )
                .map_err(|e| format!("prepare granted list: {e}"))?;
            let rows = stmt
                .query_map(params![agent], row_to_reservation)
                .map_err(|e| format!("query granted list: {e}"))?;
            let mut list = Vec::new();
            for row in rows {
                list.push(row.map_err(|e| format!("row granted list: {e}"))?);
            }
            list
        };

        tx.commit().map_err(|e| format!("commit reserve tx: {e}"))?;
        self.touch_agent(agent);

        Ok(ReserveResult {
            granted: true,
            reservations: granted_rows,
            conflicts: Vec::new(),
        })
    }

    pub fn release_files(
        &mut self,
        agent: &str,
        paths: Option<&[String]>,
    ) -> Result<(usize, Vec<Reservation>), String> {
        let agent = agent.trim();
        if agent.is_empty() {
            return Err("agent must not be empty".to_string());
        }
        self.prune_expired_reservations()?;

        let released = match paths {
            Some(list) if !list.is_empty() => {
                let mut count = 0usize;
                for p in list {
                    let norm = normalize_lease_path(p);
                    count += self
                        .conn
                        .execute(
                            "DELETE FROM reservations WHERE agent = ?1 AND path = ?2",
                            params![agent, norm],
                        )
                        .map_err(|e| format!("delete reservation: {e}"))?;
                }
                count
            }
            _ => self
                .conn
                .execute("DELETE FROM reservations WHERE agent = ?1", params![agent])
                .map_err(|e| format!("delete all agent reservations: {e}"))?,
        };

        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, agent, path, exclusive, reason, created_at_ms, expires_at_ms
                 FROM reservations WHERE agent = ?1 ORDER BY id ASC",
            )
            .map_err(|e| format!("prepare remaining reservations: {e}"))?;
        let rows = stmt
            .query_map(params![agent], row_to_reservation)
            .map_err(|e| format!("query remaining reservations: {e}"))?;
        let mut remaining = Vec::new();
        for row in rows {
            remaining.push(row.map_err(|e| format!("row remaining reservations: {e}"))?);
        }
        Ok((released, remaining))
    }
}

fn normalize_channels(channels: Option<&[String]>) -> Vec<String> {
    let mut out: Vec<String> = channels
        .unwrap_or(&[])
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if out.is_empty() {
        out.push("general".to_string());
    }
    out.sort();
    out.dedup();
    out
}

const ONLINE_ACTIVITY_GRACE_MS: i64 = 180_000;

fn row_to_agent(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentInfo> {
    let channels_json: String = row.get(2)?;
    let channels: Vec<String> =
        serde_json::from_str(&channels_json).unwrap_or_else(|_| vec!["general".to_string()]);
    let connected_count: i64 = row.get(5)?;
    let last_seen_ms: i64 = row.get(6)?;
    let is_online = connected_count > 0 || (now_ms() - last_seen_ms) < ONLINE_ACTIVITY_GRACE_MS;
    Ok(AgentInfo {
        name: row.get(0)?,
        client: row.get(1)?,
        channels,
        workspace: row.get(3)?,
        status: if is_online {
            "online".to_string()
        } else {
            "offline".to_string()
        },
        connected_count,
        last_seen_ms,
        created_at_ms: row.get(7)?,
    })
}

fn row_to_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<Message> {
    let mentions_json: String = row.get(6)?;
    let mentions: Vec<String> = serde_json::from_str(&mentions_json).unwrap_or_default();
    let meta_json: String = row.get(7)?;
    let meta: BTreeMap<String, String> = serde_json::from_str(&meta_json).unwrap_or_default();
    Ok(Message {
        id: row.get(0)?,
        channel: row.get(1)?,
        sender: row.get(2)?,
        recipient: row.get(3)?,
        thread_id: row.get(4)?,
        body: row.get(5)?,
        mentions,
        meta,
        created_at_ms: row.get(8)?,
        read_by: Vec::new(),
    })
}

fn row_to_reservation(row: &rusqlite::Row<'_>) -> rusqlite::Result<Reservation> {
    let exclusive_int: i64 = row.get(3)?;
    Ok(Reservation {
        id: row.get(0)?,
        agent: row.get(1)?,
        path: row.get(2)?,
        exclusive: exclusive_int != 0,
        reason: row.get(4)?,
        created_at_ms: row.get(5)?,
        expires_at_ms: row.get(6)?,
    })
}
