use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};

use crate::crypto::Identity;
use crate::models::{
    AppSettings, ChatMessage, Conversation, ConversationKind, DEFAULT_LISTEN_PORT, DeliveryStatus,
    FileOffer, LocalProfile, OutboxEntry, Peer, TransferStatus,
};

#[derive(Clone)]
pub struct Storage {
    conn: Arc<Mutex<Connection>>,
}

#[derive(Debug, Clone)]
pub struct HostedFile {
    pub transfer_id: String,
    pub local_path: String,
    pub file_name: String,
    pub file_size: u64,
    pub blake3_hash: String,
}

impl Storage {
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).context("create data directory")?;
        }
        let conn = Connection::open(db_path).context("open sqlite db")?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let storage = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        storage.init_schema()?;
        Ok(storage)
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS profile (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                peer_id TEXT NOT NULL,
                display_name TEXT NOT NULL,
                ed25519_secret_b64 TEXT NOT NULL,
                ed25519_public_b64 TEXT NOT NULL,
                listen_port INTEGER NOT NULL,
                download_dir TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS peers (
                peer_id TEXT PRIMARY KEY,
                display_name TEXT NOT NULL,
                ed25519_public_b64 TEXT NOT NULL,
                tailscale_ip TEXT NOT NULL,
                dns_name TEXT,
                port INTEGER NOT NULL,
                online INTEGER NOT NULL DEFAULT 0,
                last_seen TEXT
            );

            CREATE TABLE IF NOT EXISTS conversations (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                title TEXT NOT NULL,
                member_ids_json TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                last_message_preview TEXT NOT NULL DEFAULT '',
                unread_count INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS messages (
                id TEXT PRIMARY KEY,
                conversation_id TEXT NOT NULL,
                sender_peer_id TEXT NOT NULL,
                sender_name TEXT NOT NULL,
                body TEXT NOT NULL,
                file_offer_json TEXT,
                timestamp TEXT NOT NULL,
                delivery TEXT NOT NULL,
                is_outgoing INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_messages_conv_ts
                ON messages(conversation_id, timestamp);

            CREATE TABLE IF NOT EXISTS outbox (
                id TEXT PRIMARY KEY,
                target_peer_id TEXT NOT NULL,
                conversation_id TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS hosted_files (
                transfer_id TEXT PRIMARY KEY,
                local_path TEXT NOT NULL,
                file_name TEXT NOT NULL,
                file_size INTEGER NOT NULL,
                blake3_hash TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS settings (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                close_to_tray INTEGER NOT NULL DEFAULT 1,
                tray_unread_badge INTEGER NOT NULL DEFAULT 1,
                desktop_notifications INTEGER NOT NULL DEFAULT 1,
                notification_previews INTEGER NOT NULL DEFAULT 1,
                dark_mode INTEGER NOT NULL DEFAULT 1,
                zoom_percent INTEGER NOT NULL DEFAULT 100,
                last_seen_version TEXT NOT NULL DEFAULT '',
                launch_at_startup INTEGER NOT NULL DEFAULT 1
            );
            ",
        )?;
        // Safe migrations for existing databases.
        let _ = conn.execute(
            "ALTER TABLE settings ADD COLUMN zoom_percent INTEGER NOT NULL DEFAULT 100",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE settings ADD COLUMN last_seen_version TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE settings ADD COLUMN launch_at_startup INTEGER NOT NULL DEFAULT 1",
            [],
        );
        Ok(())
    }

    pub fn load_or_create_profile(&self, default_name: &str, download_dir: &str) -> Result<LocalProfile> {
        let conn = self.conn.lock().unwrap();
        let existing: Option<LocalProfile> = conn
            .query_row(
                "SELECT peer_id, display_name, ed25519_secret_b64, ed25519_public_b64, listen_port, download_dir FROM profile WHERE id = 1",
                [],
                |row| {
                    Ok(LocalProfile {
                        peer_id: row.get(0)?,
                        display_name: row.get(1)?,
                        ed25519_secret_b64: row.get(2)?,
                        ed25519_public_b64: row.get(3)?,
                        listen_port: row.get::<_, i64>(4)? as u16,
                        download_dir: row.get(5)?,
                    })
                },
            )
            .optional()?;

        if let Some(p) = existing {
            return Ok(p);
        }

        let id = Identity::generate();
        let profile = LocalProfile {
            peer_id: id.peer_id.clone(),
            display_name: default_name.to_string(),
            ed25519_secret_b64: id.secret_b64(),
            ed25519_public_b64: id.public_b64(),
            listen_port: DEFAULT_LISTEN_PORT,
            download_dir: download_dir.to_string(),
        };

        conn.execute(
            "INSERT INTO profile (id, peer_id, display_name, ed25519_secret_b64, ed25519_public_b64, listen_port, download_dir)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                profile.peer_id,
                profile.display_name,
                profile.ed25519_secret_b64,
                profile.ed25519_public_b64,
                profile.listen_port as i64,
                profile.download_dir,
            ],
        )?;
        Ok(profile)
    }

    pub fn update_display_name(&self, name: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE profile SET display_name = ?1 WHERE id = 1", params![name])?;
        Ok(())
    }

    pub fn update_download_dir(&self, dir: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE profile SET download_dir = ?1 WHERE id = 1", params![dir])?;
        Ok(())
    }

    pub fn update_listen_port(&self, port: u16) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE profile SET listen_port = ?1 WHERE id = 1", params![port as i64])?;
        Ok(())
    }

    pub fn load_settings(&self) -> Result<AppSettings> {
        let conn = self.conn.lock().unwrap();
        let existing: Option<AppSettings> = conn
            .query_row(
                "SELECT close_to_tray, tray_unread_badge, desktop_notifications, notification_previews, dark_mode, zoom_percent, last_seen_version, launch_at_startup FROM settings WHERE id = 1",
                [],
                |row| {
                    Ok(AppSettings {
                        close_to_tray: row.get::<_, i64>(0)? != 0,
                        tray_unread_badge: row.get::<_, i64>(1)? != 0,
                        desktop_notifications: row.get::<_, i64>(2)? != 0,
                        notification_previews: row.get::<_, i64>(3)? != 0,
                        dark_mode: row.get::<_, i64>(4)? != 0,
                        zoom_percent: (row.get::<_, i64>(5)? as u32).clamp(70, 160),
                        last_seen_version: row.get::<_, String>(6).unwrap_or_default(),
                        launch_at_startup: row.get::<_, i64>(7).unwrap_or(1) != 0,
                    })
                },
            )
            .optional()?;
        if let Some(s) = existing {
            return Ok(s);
        }
        let defaults = AppSettings::default();
        conn.execute(
            "INSERT INTO settings (id, close_to_tray, tray_unread_badge, desktop_notifications, notification_previews, dark_mode, zoom_percent, last_seen_version, launch_at_startup)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                defaults.close_to_tray as i64,
                defaults.tray_unread_badge as i64,
                defaults.desktop_notifications as i64,
                defaults.notification_previews as i64,
                defaults.dark_mode as i64,
                defaults.zoom_percent as i64,
                defaults.last_seen_version,
                defaults.launch_at_startup as i64,
            ],
        )?;
        Ok(defaults)
    }

    pub fn save_settings(&self, s: &AppSettings) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let zoom = s.zoom_percent.clamp(70, 160);
        conn.execute(
            "INSERT INTO settings (id, close_to_tray, tray_unread_badge, desktop_notifications, notification_previews, dark_mode, zoom_percent, last_seen_version, launch_at_startup)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
               close_to_tray = excluded.close_to_tray,
               tray_unread_badge = excluded.tray_unread_badge,
               desktop_notifications = excluded.desktop_notifications,
               notification_previews = excluded.notification_previews,
               dark_mode = excluded.dark_mode,
               zoom_percent = excluded.zoom_percent,
               last_seen_version = excluded.last_seen_version,
               launch_at_startup = excluded.launch_at_startup",
            params![
                s.close_to_tray as i64,
                s.tray_unread_badge as i64,
                s.desktop_notifications as i64,
                s.notification_previews as i64,
                s.dark_mode as i64,
                zoom as i64,
                s.last_seen_version,
                s.launch_at_startup as i64,
            ],
        )?;
        Ok(())
    }

    pub fn total_unread_count(&self) -> Result<u32> {
        let conn = self.conn.lock().unwrap();
        let total: i64 = conn.query_row(
            "SELECT COALESCE(SUM(unread_count), 0) FROM conversations",
            [],
            |row| row.get(0),
        )?;
        Ok(total.max(0) as u32)
    }

    pub fn upsert_peer(&self, peer: &Peer) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let last_seen = peer.last_seen.map(|t| t.to_rfc3339());
        conn.execute(
            "INSERT INTO peers (peer_id, display_name, ed25519_public_b64, tailscale_ip, dns_name, port, online, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(peer_id) DO UPDATE SET
               display_name = excluded.display_name,
               tailscale_ip = CASE WHEN excluded.tailscale_ip != '' THEN excluded.tailscale_ip ELSE peers.tailscale_ip END,
               dns_name = COALESCE(excluded.dns_name, peers.dns_name),
               port = excluded.port,
               online = excluded.online,
               last_seen = COALESCE(excluded.last_seen, peers.last_seen)",
            params![
                peer.peer_id,
                peer.display_name,
                peer.ed25519_public_b64,
                peer.tailscale_ip,
                peer.dns_name,
                peer.port as i64,
                if peer.online { 1 } else { 0 },
                last_seen,
            ],
        )?;
        Ok(())
    }

    pub fn set_peer_online(&self, peer_id: &str, online: bool) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE peers SET online = ?1, last_seen = ?2 WHERE peer_id = ?3",
            params![if online { 1 } else { 0 }, now, peer_id],
        )?;
        Ok(())
    }

    pub fn get_peer(&self, peer_id: &str) -> Result<Option<Peer>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT peer_id, display_name, ed25519_public_b64, tailscale_ip, dns_name, port, online, last_seen FROM peers WHERE peer_id = ?1",
            params![peer_id],
            row_to_peer,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn list_peers(&self) -> Result<Vec<Peer>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT peer_id, display_name, ed25519_public_b64, tailscale_ip, dns_name, port, online, last_seen
             FROM peers ORDER BY online DESC, LOWER(display_name) ASC",
        )?;
        let rows = stmt.query_map([], row_to_peer)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn upsert_conversation(&self, conv: &Conversation) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let kind = match conv.kind {
            ConversationKind::Direct => "direct",
            ConversationKind::Group => "group",
        };
        let members_json = serde_json::to_string(&conv.member_ids)?;
        conn.execute(
            "INSERT INTO conversations (id, kind, title, member_ids_json, created_at, updated_at, last_message_preview, unread_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
               title = excluded.title,
               member_ids_json = excluded.member_ids_json,
               updated_at = excluded.updated_at,
               last_message_preview = CASE WHEN excluded.last_message_preview != '' THEN excluded.last_message_preview ELSE conversations.last_message_preview END,
               unread_count = excluded.unread_count",
            params![
                conv.id,
                kind,
                conv.title,
                members_json,
                conv.created_at.to_rfc3339(),
                conv.updated_at.to_rfc3339(),
                conv.last_message_preview,
                conv.unread_count as i64,
            ],
        )?;
        Ok(())
    }

    pub fn get_conversation(&self, conv_id: &str) -> Result<Option<Conversation>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, kind, title, member_ids_json, created_at, updated_at, last_message_preview, unread_count
             FROM conversations WHERE id = ?1",
            params![conv_id],
            row_to_conversation,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn list_conversations(&self) -> Result<Vec<Conversation>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, kind, title, member_ids_json, created_at, updated_at, last_message_preview, unread_count
             FROM conversations ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], row_to_conversation)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn clear_unread(&self, conv_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE conversations SET unread_count = 0 WHERE id = ?1",
            params![conv_id],
        )?;
        Ok(())
    }

    pub fn increment_unread(&self, conv_id: &str, preview: &str, updated_at: DateTime<Utc>) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE conversations SET unread_count = unread_count + 1, last_message_preview = ?1, updated_at = ?2 WHERE id = ?3",
            params![preview, updated_at.to_rfc3339(), conv_id],
        )?;
        Ok(())
    }

    pub fn update_conversation_preview(&self, conv_id: &str, preview: &str, updated_at: DateTime<Utc>) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE conversations SET last_message_preview = ?1, updated_at = ?2 WHERE id = ?3",
            params![preview, updated_at.to_rfc3339(), conv_id],
        )?;
        Ok(())
    }

    pub fn insert_message(&self, msg: &ChatMessage) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let offer_json = msg
            .file_offer
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let delivery = delivery_to_str(msg.delivery);
        let changed = conn.execute(
            "INSERT OR IGNORE INTO messages
             (id, conversation_id, sender_peer_id, sender_name, body, file_offer_json, timestamp, delivery, is_outgoing)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                msg.id,
                msg.conversation_id,
                msg.sender_peer_id,
                msg.sender_name,
                msg.body,
                offer_json,
                msg.timestamp.to_rfc3339(),
                delivery,
                if msg.is_outgoing { 1 } else { 0 },
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn update_message_delivery(&self, message_id: &str, status: DeliveryStatus) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE messages SET delivery = ?1 WHERE id = ?2",
            params![delivery_to_str(status), message_id],
        )?;
        Ok(())
    }

    pub fn update_file_offer(
        &self,
        transfer_id: &str,
        status: TransferStatus,
        bytes_transferred: u64,
        local_path: Option<String>,
        error_message: Option<String>,
    ) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, conversation_id, file_offer_json FROM messages WHERE file_offer_json IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut target: Option<(String, String, FileOffer)> = None;
        for row in rows {
            let (msg_id, conv_id, json) = row?;
            if let Ok(offer) = serde_json::from_str::<FileOffer>(&json) {
                if offer.transfer_id == transfer_id {
                    target = Some((msg_id, conv_id, offer));
                    break;
                }
            }
        }
        drop(stmt);

        if let Some((msg_id, conv_id, mut offer)) = target {
            offer.status = status;
            offer.bytes_transferred = bytes_transferred;
            if let Some(p) = local_path {
                offer.local_path = Some(p);
            }
            offer.error_message = error_message;
            let new_json = serde_json::to_string(&offer)?;
            conn.execute(
                "UPDATE messages SET file_offer_json = ?1 WHERE id = ?2",
                params![new_json, msg_id],
            )?;
            return Ok(Some(conv_id));
        }
        Ok(None)
    }

    pub fn get_file_offer(&self, transfer_id: &str) -> Result<Option<FileOffer>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT file_offer_json FROM messages WHERE file_offer_json IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for row in rows {
            if let Ok(offer) = serde_json::from_str::<FileOffer>(&row?) {
                if offer.transfer_id == transfer_id {
                    return Ok(Some(offer));
                }
            }
        }
        Ok(None)
    }

    pub fn list_messages(&self, conv_id: &str) -> Result<Vec<ChatMessage>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, conversation_id, sender_peer_id, sender_name, body, file_offer_json, timestamp, delivery, is_outgoing
             FROM messages WHERE conversation_id = ?1 ORDER BY timestamp ASC",
        )?;
        let rows = stmt.query_map(params![conv_id], row_to_message)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn enqueue_outbox(&self, entry: &OutboxEntry) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO outbox (id, target_peer_id, conversation_id, payload_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                entry.id,
                entry.target_peer_id,
                entry.conversation_id,
                entry.payload_json,
                entry.created_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn list_outbox_for_peer(&self, peer_id: &str) -> Result<Vec<OutboxEntry>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, target_peer_id, conversation_id, payload_json, created_at
             FROM outbox WHERE target_peer_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map(params![peer_id], |row| {
            let ts: String = row.get(4)?;
            Ok(OutboxEntry {
                id: row.get(0)?,
                target_peer_id: row.get(1)?,
                conversation_id: row.get(2)?,
                payload_json: row.get(3)?,
                created_at: DateTime::parse_from_rfc3339(&ts)
                    .map(|d| d.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now()),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_all_outbox(&self) -> Result<Vec<OutboxEntry>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, target_peer_id, conversation_id, payload_json, created_at
             FROM outbox ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let ts: String = row.get(4)?;
            Ok(OutboxEntry {
                id: row.get(0)?,
                target_peer_id: row.get(1)?,
                conversation_id: row.get(2)?,
                payload_json: row.get(3)?,
                created_at: DateTime::parse_from_rfc3339(&ts)
                    .map(|d| d.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now()),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn remove_outbox(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM outbox WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn register_hosted_file(&self, file: &HostedFile) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO hosted_files (transfer_id, local_path, file_name, file_size, blake3_hash)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                file.transfer_id,
                file.local_path,
                file.file_name,
                file.file_size as i64,
                file.blake3_hash,
            ],
        )?;
        Ok(())
    }

    pub fn get_hosted_file(&self, transfer_id: &str) -> Result<Option<HostedFile>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT transfer_id, local_path, file_name, file_size, blake3_hash FROM hosted_files WHERE transfer_id = ?1",
            params![transfer_id],
            |row| {
                Ok(HostedFile {
                    transfer_id: row.get(0)?,
                    local_path: row.get(1)?,
                    file_name: row.get(2)?,
                    file_size: row.get::<_, i64>(3)? as u64,
                    blake3_hash: row.get(4)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }
}

fn row_to_peer(row: &rusqlite::Row<'_>) -> rusqlite::Result<Peer> {
    let last_seen: Option<String> = row.get(7)?;
    Ok(Peer {
        peer_id: row.get(0)?,
        display_name: row.get(1)?,
        ed25519_public_b64: row.get(2)?,
        tailscale_ip: row.get(3)?,
        dns_name: row.get(4)?,
        port: row.get::<_, i64>(5)? as u16,
        online: row.get::<_, i64>(6)? != 0,
        last_seen: last_seen
            .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
            .map(|d| d.with_timezone(&Utc)),
    })
}

fn row_to_conversation(row: &rusqlite::Row<'_>) -> rusqlite::Result<Conversation> {
    let kind_str: String = row.get(1)?;
    let members_json: String = row.get(3)?;
    let created: String = row.get(4)?;
    let updated: String = row.get(5)?;
    Ok(Conversation {
        id: row.get(0)?,
        kind: if kind_str == "group" {
            ConversationKind::Group
        } else {
            ConversationKind::Direct
        },
        title: row.get(2)?,
        member_ids: serde_json::from_str(&members_json).unwrap_or_default(),
        created_at: DateTime::parse_from_rfc3339(&created)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
        updated_at: DateTime::parse_from_rfc3339(&updated)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
        last_message_preview: row.get(6)?,
        unread_count: row.get::<_, i64>(7)? as u32,
    })
}

fn row_to_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<ChatMessage> {
    let offer_json: Option<String> = row.get(5)?;
    let ts: String = row.get(6)?;
    let delivery_str: String = row.get(7)?;
    Ok(ChatMessage {
        id: row.get(0)?,
        conversation_id: row.get(1)?,
        sender_peer_id: row.get(2)?,
        sender_name: row.get(3)?,
        body: row.get(4)?,
        file_offer: offer_json.and_then(|j| serde_json::from_str(&j).ok()),
        timestamp: DateTime::parse_from_rfc3339(&ts)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
        delivery: str_to_delivery(&delivery_str),
        is_outgoing: row.get::<_, i64>(8)? != 0,
    })
}

fn delivery_to_str(d: DeliveryStatus) -> &'static str {
    match d {
        DeliveryStatus::Queued => "queued",
        DeliveryStatus::Sent => "sent",
        DeliveryStatus::Delivered => "delivered",
        DeliveryStatus::Failed => "failed",
    }
}

fn str_to_delivery(s: &str) -> DeliveryStatus {
    match s {
        "queued" => DeliveryStatus::Queued,
        "sent" => DeliveryStatus::Sent,
        "delivered" => DeliveryStatus::Delivered,
        "failed" => DeliveryStatus::Failed,
        _ => DeliveryStatus::Sent,
    }
}
