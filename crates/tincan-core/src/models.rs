use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const DEFAULT_LISTEN_PORT: u16 = 48721;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalProfile {
    pub peer_id: String,
    pub display_name: String,
    pub ed25519_secret_b64: String,
    pub ed25519_public_b64: String,
    pub listen_port: u16,
    pub download_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppSettings {
    pub close_to_tray: bool,
    pub tray_unread_badge: bool,
    pub desktop_notifications: bool,
    pub notification_previews: bool,
    pub dark_mode: bool,
    pub zoom_percent: u32,
    #[serde(default)]
    pub last_seen_version: String,
    #[serde(default = "default_true")]
    pub launch_at_startup: bool,
}

fn default_true() -> bool {
    true
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            close_to_tray: true,
            tray_unread_badge: true,
            desktop_notifications: true,
            notification_previews: true,
            dark_mode: true,
            zoom_percent: 100,
            last_seen_version: String::new(),
            launch_at_startup: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Peer {
    pub peer_id: String,
    pub display_name: String,
    pub ed25519_public_b64: String,
    pub tailscale_ip: String,
    pub dns_name: Option<String>,
    pub port: u16,
    pub online: bool,
    pub last_seen: Option<DateTime<Utc>>,
}

impl Peer {
    pub fn socket_addr(&self) -> String {
        let host = if !self.tailscale_ip.is_empty() {
            &self.tailscale_ip
        } else if let Some(dns) = &self.dns_name {
            dns.as_str()
        } else {
            "127.0.0.1"
        };
        if host.contains(':') && !host.starts_with('[') {
            format!("[{}]:{}", host, self.port)
        } else {
            format!("{}:{}", host, self.port)
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum ConversationKind {
    Direct,
    Group,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Conversation {
    pub id: String,
    pub kind: ConversationKind,
    pub title: String,
    pub member_ids: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_message_preview: String,
    pub unread_count: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum DeliveryStatus {
    Queued,
    Sent,
    Delivered,
    Failed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum TransferStatus {
    Available,
    Downloading,
    Completed,
    Declined,
    Canceled,
    Failed,
    Hosting,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileOffer {
    pub transfer_id: String,
    pub file_name: String,
    pub file_size: u64,
    pub blake3_hash: String,
    pub sender_peer_id: String,
    pub local_path: Option<String>,
    pub status: TransferStatus,
    pub bytes_transferred: u64,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: String,
    pub conversation_id: String,
    pub sender_peer_id: String,
    pub sender_name: String,
    pub body: String,
    pub file_offer: Option<FileOffer>,
    pub timestamp: DateTime<Utc>,
    pub delivery: DeliveryStatus,
    pub is_outgoing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboxEntry {
    pub id: String,
    pub target_peer_id: String,
    pub conversation_id: String,
    pub payload_json: String,
    pub created_at: DateTime<Utc>,
}

pub const MAX_INLINE_MEDIA_BYTES: u64 = 25 * 1024 * 1024; // 25 MiB auto-preview limit

/// Returns true if a file should automatically download and render inline as an image or GIF.
pub fn is_inline_media(file_name: &str, file_size: u64) -> bool {
    if file_size == 0 || file_size > MAX_INLINE_MEDIA_BYTES {
        return false;
    }
    let ext = file_name
        .rsplit('.')
        .next()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp")
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut size = bytes as f64;
    let mut idx = 0;
    while size >= 1024.0 && idx < UNITS.len() - 1 {
        size /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{} B", bytes)
    } else {
        format!("{:.1} {}", size, UNITS[idx])
    }
}
