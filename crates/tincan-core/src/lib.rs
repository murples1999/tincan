pub mod crypto;
pub mod invite;
pub mod models;
pub mod network;
pub mod protocol;
pub mod storage;
pub mod tailscale;
pub mod transfer;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use directories::{ProjectDirs, UserDirs};
use tokio::sync::{Mutex, RwLock, broadcast};
use tokio::time::Duration;
use uuid::Uuid;

use crate::crypto::Identity;
use crate::invite::{InviteMember, InvitePayload};
use crate::models::{
    AppSettings, ChatMessage, Conversation, ConversationKind, DeliveryStatus, FileOffer,
    LocalProfile, Peer, TransferStatus,
};
use crate::network::{
    NetworkContext, deliver_or_queue, direct_conversation_id, ensure_direct_conversation,
    flush_outbox, start_listener,
};
use crate::protocol::ControlMessage;
use crate::storage::{HostedFile, Storage};
use crate::tailscale::{TailscaleState, detect_tailscale};
use crate::transfer::{download_file_stream, hash_file_streaming};

#[derive(Debug, Clone)]
pub enum EngineEvent {
    TailscaleUpdated(TailscaleState),
    PeersUpdated,
    ConversationsUpdated,
    MessageReceived {
        conversation_id: String,
        sender_name: Option<String>,
        preview: Option<String>,
        incoming: bool,
    },
    FileOffered {
        conversation_id: String,
        transfer_id: String,
        file_name: String,
        file_size: u64,
    },
    TransferUpdated {
        transfer_id: String,
        status: TransferStatus,
        bytes_transferred: u64,
        total_bytes: u64,
        local_path: Option<String>,
        error: Option<String>,
    },
    Notice(String),
}

pub struct TinCanEngine {
    ctx: Arc<NetworkContext>,
    tailscale_state: Arc<RwLock<TailscaleState>>,
    active_downloads: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
}

impl TinCanEngine {
    pub async fn start_default() -> Result<Self> {
        let proj = ProjectDirs::from("dev", "tincan", "TinCan")
            .ok_or_else(|| anyhow!("Could not determine application data directory"))?;
        let db_path = proj.data_dir().join("tincan.db");
        let download_dir = UserDirs::new()
            .and_then(|u| u.download_dir().map(|d| d.join("TinCan")))
            .unwrap_or_else(|| proj.data_dir().join("downloads"));
        let default_name = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "TinCan User".into());

        Self::start_with_paths(&db_path, &download_dir, &default_name, None).await
    }

    pub async fn start_with_paths(
        db_path: &Path,
        download_dir: &Path,
        default_name: &str,
        preferred_port: Option<u16>,
    ) -> Result<Self> {
        let storage = Storage::open(db_path)?;
        let mut profile =
            storage.load_or_create_profile(default_name, &download_dir.to_string_lossy())?;
        if let Some(p) = preferred_port {
            profile.listen_port = p;
        }
        let identity = Identity::from_secret_b64(&profile.ed25519_secret_b64)?;
        let (event_tx, _) = broadcast::channel(256);

        let ctx = Arc::new(NetworkContext {
            identity,
            profile: Arc::new(RwLock::new(profile.clone())),
            storage,
            event_tx,
        });

        start_listener(ctx.clone(), profile.listen_port).await?;

        let initial_ts = detect_tailscale().await;
        let tailscale_state = Arc::new(RwLock::new(initial_ts));

        // Background outbox flush + Tailscale status monitor (polls faster while setting up).
        let bg_ctx = ctx.clone();
        let bg_ts = tailscale_state.clone();
        tokio::spawn(async move {
            let mut tick_count: u64 = 0;
            loop {
                let connected = bg_ts.read().await.is_connected();
                tokio::time::sleep(Duration::from_secs(if connected { 6 } else { 3 })).await;
                tick_count += 1;
                flush_outbox(bg_ctx.clone()).await;

                if !connected || tick_count % 3 == 0 {
                    let latest = detect_tailscale().await;
                    let mut guard = bg_ts.write().await;
                    if *guard != latest {
                        *guard = latest.clone();
                        let _ = bg_ctx.event_tx.send(EngineEvent::TailscaleUpdated(latest));
                    }
                }
            }
        });

        Ok(Self {
            ctx,
            tailscale_state,
            active_downloads: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.ctx.event_tx.subscribe()
    }

    pub async fn profile(&self) -> LocalProfile {
        self.ctx.profile.read().await.clone()
    }

    pub async fn tailscale_state(&self) -> TailscaleState {
        self.tailscale_state.read().await.clone()
    }

    pub async fn refresh_tailscale(&self) -> TailscaleState {
        let latest = detect_tailscale().await;
        *self.tailscale_state.write().await = latest.clone();
        let _ = self
            .ctx
            .event_tx
            .send(EngineEvent::TailscaleUpdated(latest.clone()));
        latest
    }

    pub async fn set_display_name(&self, name: &str) -> Result<()> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("Username cannot be empty"));
        }
        self.ctx.storage.update_display_name(trimmed)?;
        let (port, ts_ip, dns_name) = {
            let mut p = self.ctx.profile.write().await;
            p.display_name = trimmed.to_string();
            let ts = self.tailscale_state.read().await;
            (
                p.listen_port,
                ts.self_ip().unwrap_or("").to_string(),
                ts.dns_name().map(str::to_string),
            )
        };

        // Broadcast updated username to all known peers.
        if let Ok(peers) = self.ctx.storage.list_peers() {
            for peer in peers {
                let ctx = self.ctx.clone();
                let msg = ControlMessage::ProfileUpdate {
                    display_name: trimmed.to_string(),
                    tailscale_ip: ts_ip.clone(),
                    dns_name: dns_name.clone(),
                    port,
                };
                let conv_id = direct_conversation_id(&self.ctx.identity.peer_id, &peer.peer_id);
                tokio::spawn(async move {
                    deliver_or_queue(ctx, peer.peer_id, conv_id, msg, None).await;
                });
            }
        }
        Ok(())
    }

    pub async fn set_download_dir(&self, dir: &str) -> Result<()> {
        self.ctx.storage.update_download_dir(dir)?;
        self.ctx.profile.write().await.download_dir = dir.to_string();
        Ok(())
    }

    pub fn load_settings(&self) -> Result<AppSettings> {
        self.ctx.storage.load_settings()
    }

    pub fn save_settings(&self, settings: &AppSettings) -> Result<()> {
        self.ctx.storage.save_settings(settings)
    }

    pub fn total_unread_count(&self) -> u32 {
        self.ctx.storage.total_unread_count().unwrap_or(0)
    }

    /// Populate an isolated demo database with realistic DMs, a group chat, unread counts,
    /// and file offers so the UI can be previewed immediately.
    pub async fn seed_demo_data(&self) -> Result<()> {
        if !self.ctx.storage.list_conversations()?.is_empty() {
            return Ok(());
        }

        let profile = self.profile().await;
        let now = Utc::now();

        let maya_id = Identity::generate();
        let alex_id = Identity::generate();
        let sam_id = Identity::generate();

        let maya = Peer {
            peer_id: maya_id.peer_id.clone(),
            display_name: "Maya".into(),
            ed25519_public_b64: maya_id.public_b64(),
            tailscale_ip: "100.82.14.9".into(),
            dns_name: Some("maya-macbook.tailnet.ts.net".into()),
            port: 48721,
            online: true,
            last_seen: Some(now),
        };
        let alex = Peer {
            peer_id: alex_id.peer_id.clone(),
            display_name: "Alex".into(),
            ed25519_public_b64: alex_id.public_b64(),
            tailscale_ip: "100.101.42.17".into(),
            dns_name: Some("alex-desktop.tailnet.ts.net".into()),
            port: 48721,
            online: false,
            last_seen: Some(now - chrono::Duration::minutes(24)),
        };
        let sam = Peer {
            peer_id: sam_id.peer_id.clone(),
            display_name: "Sam".into(),
            ed25519_public_b64: sam_id.public_b64(),
            tailscale_ip: "100.77.5.203".into(),
            dns_name: Some("sam-linux.tailnet.ts.net".into()),
            port: 48721,
            online: true,
            last_seen: Some(now),
        };

        self.ctx.storage.upsert_peer(&maya)?;
        self.ctx.storage.upsert_peer(&alex)?;
        self.ctx.storage.upsert_peer(&sam)?;

        // 1. DM with Maya (active conversation with text + opt-in 4.8 GB file offer)
        let dm_maya = direct_conversation_id(&profile.peer_id, &maya.peer_id);
        self.ctx.storage.upsert_conversation(&Conversation {
            id: dm_maya.clone(),
            kind: ConversationKind::Direct,
            title: "Maya".into(),
            member_ids: vec![profile.peer_id.clone(), maya.peer_id.clone()],
            created_at: now - chrono::Duration::hours(2),
            updated_at: now - chrono::Duration::minutes(1),
            last_message_preview: "📎 vacation_4k_raw.mov".into(),
            unread_count: 0,
        })?;

        let maya_msgs = vec![
            ChatMessage {
                id: Uuid::new_v4().to_string(),
                conversation_id: dm_maya.clone(),
                sender_peer_id: maya.peer_id.clone(),
                sender_name: "Maya".into(),
                body: "Hey! Just pasted your TinCan invite code — super clean setup!".into(),
                file_offer: None,
                timestamp: now - chrono::Duration::minutes(18),
                delivery: DeliveryStatus::Delivered,
                is_outgoing: false,
            },
            ChatMessage {
                id: Uuid::new_v4().to_string(),
                conversation_id: dm_maya.clone(),
                sender_peer_id: profile.peer_id.clone(),
                sender_name: profile.display_name.clone(),
                body: "### TinCan Quick Notes\n- **Double-encrypted** via Tailscale WireGuard + ChaCha20-Poly1305\n- *Native Markdown* & Shift+Enter multiline support\n\n> Zero central servers — straight peer-to-peer.\n\n```rust\nlet invite = engine.generate_direct_invite().await?;\n```".into(),
                file_offer: None,
                timestamp: now - chrono::Duration::minutes(16),
                delivery: DeliveryStatus::Delivered,
                is_outgoing: true,
            },
            ChatMessage {
                id: Uuid::new_v4().to_string(),
                conversation_id: dm_maya.clone(),
                sender_peer_id: profile.peer_id.clone(),
                sender_name: profile.display_name.clone(),
                body: "Shared a file: design_notes.pdf".into(),
                file_offer: Some(FileOffer {
                    transfer_id: Uuid::new_v4().to_string(),
                    file_name: "design_notes.pdf".into(),
                    file_size: 4_820_000,
                    blake3_hash: String::new(),
                    sender_peer_id: profile.peer_id.clone(),
                    local_path: None,
                    status: TransferStatus::Hosting,
                    bytes_transferred: 4_820_000,
                    error_message: None,
                }),
                timestamp: now - chrono::Duration::minutes(12),
                delivery: DeliveryStatus::Delivered,
                is_outgoing: true,
            },
            ChatMessage {
                id: Uuid::new_v4().to_string(),
                conversation_id: dm_maya.clone(),
                sender_peer_id: maya.peer_id.clone(),
                sender_name: "Maya".into(),
                body: "Awesome, dropping the raw 4K footage here — grab it whenever you want, it won't download until you click!".into(),
                file_offer: None,
                timestamp: now - chrono::Duration::minutes(3),
                delivery: DeliveryStatus::Delivered,
                is_outgoing: false,
            },
            ChatMessage {
                id: Uuid::new_v4().to_string(),
                conversation_id: dm_maya.clone(),
                sender_peer_id: maya.peer_id.clone(),
                sender_name: "Maya".into(),
                body: "Shared a file: vacation_4k_raw.mov".into(),
                file_offer: Some(FileOffer {
                    transfer_id: Uuid::new_v4().to_string(),
                    file_name: "vacation_4k_raw.mov".into(),
                    file_size: 5_153_960_755, // 4.8 GB
                    blake3_hash: String::new(),
                    sender_peer_id: maya.peer_id.clone(),
                    local_path: None,
                    status: TransferStatus::Available,
                    bytes_transferred: 0,
                    error_message: None,
                }),
                timestamp: now - chrono::Duration::minutes(1),
                delivery: DeliveryStatus::Delivered,
                is_outgoing: false,
            },
        ];
        for m in maya_msgs {
            self.ctx.storage.insert_message(&m)?;
        }

        // 2. Group Chat: "Weekend Squad" (1 unread)
        let grp_id = "grp:demo-weekend-squad".to_string();
        self.ctx.storage.upsert_conversation(&Conversation {
            id: grp_id.clone(),
            kind: ConversationKind::Group,
            title: "Weekend Squad".into(),
            member_ids: vec![
                profile.peer_id.clone(),
                maya.peer_id.clone(),
                alex.peer_id.clone(),
                sam.peer_id.clone(),
            ],
            created_at: now - chrono::Duration::hours(5),
            updated_at: now - chrono::Duration::minutes(5),
            last_message_preview: "Sam: Who's bringing the extra tent?".into(),
            unread_count: 1,
        })?;

        let grp_msgs = vec![
            ChatMessage {
                id: Uuid::new_v4().to_string(),
                conversation_id: grp_id.clone(),
                sender_peer_id: alex.peer_id.clone(),
                sender_name: "Alex".into(),
                body: "Uploaded the trail GPX map for Saturday morning!".into(),
                file_offer: None,
                timestamp: now - chrono::Duration::minutes(42),
                delivery: DeliveryStatus::Delivered,
                is_outgoing: false,
            },
            ChatMessage {
                id: Uuid::new_v4().to_string(),
                conversation_id: grp_id.clone(),
                sender_peer_id: alex.peer_id.clone(),
                sender_name: "Alex".into(),
                body: "Shared a file: ridge_loop_trail.gpx".into(),
                file_offer: Some(FileOffer {
                    transfer_id: Uuid::new_v4().to_string(),
                    file_name: "ridge_loop_trail.gpx".into(),
                    file_size: 842_100,
                    blake3_hash: String::new(),
                    sender_peer_id: alex.peer_id.clone(),
                    local_path: Some(format!("{}/ridge_loop_trail.gpx", profile.download_dir)),
                    status: TransferStatus::Completed,
                    bytes_transferred: 842_100,
                    error_message: None,
                }),
                timestamp: now - chrono::Duration::minutes(41),
                delivery: DeliveryStatus::Delivered,
                is_outgoing: false,
            },
            ChatMessage {
                id: Uuid::new_v4().to_string(),
                conversation_id: grp_id.clone(),
                sender_peer_id: profile.peer_id.clone(),
                sender_name: profile.display_name.clone(),
                body: "Got it saved! I'll bring coffee and the stove.".into(),
                file_offer: None,
                timestamp: now - chrono::Duration::minutes(20),
                delivery: DeliveryStatus::Delivered,
                is_outgoing: true,
            },
            ChatMessage {
                id: Uuid::new_v4().to_string(),
                conversation_id: grp_id.clone(),
                sender_peer_id: sam.peer_id.clone(),
                sender_name: "Sam".into(),
                body: "Who's bringing the extra tent?".into(),
                file_offer: None,
                timestamp: now - chrono::Duration::minutes(5),
                delivery: DeliveryStatus::Delivered,
                is_outgoing: false,
            },
        ];
        for m in grp_msgs {
            self.ctx.storage.insert_message(&m)?;
        }

        // 3. DM with Alex (offline peer, 2 unread messages — shows unread badge in sidebar & tray!)
        let dm_alex = direct_conversation_id(&profile.peer_id, &alex.peer_id);
        self.ctx.storage.upsert_conversation(&Conversation {
            id: dm_alex.clone(),
            kind: ConversationKind::Direct,
            title: "Alex".into(),
            member_ids: vec![profile.peer_id.clone(), alex.peer_id.clone()],
            created_at: now - chrono::Duration::hours(4),
            updated_at: now - chrono::Duration::minutes(25),
            last_message_preview: "Ping me when you're free to test the 15 GB archive!".into(),
            unread_count: 2,
        })?;

        let alex_msgs = vec![
            ChatMessage {
                id: Uuid::new_v4().to_string(),
                conversation_id: dm_alex.clone(),
                sender_peer_id: alex.peer_id.clone(),
                sender_name: "Alex".into(),
                body: "Leaving my desktop offline for a bit — messages will queue automatically.".into(),
                file_offer: None,
                timestamp: now - chrono::Duration::minutes(27),
                delivery: DeliveryStatus::Delivered,
                is_outgoing: false,
            },
            ChatMessage {
                id: Uuid::new_v4().to_string(),
                conversation_id: dm_alex.clone(),
                sender_peer_id: alex.peer_id.clone(),
                sender_name: "Alex".into(),
                body: "Ping me when you're free to test the 15 GB archive!".into(),
                file_offer: None,
                timestamp: now - chrono::Duration::minutes(25),
                delivery: DeliveryStatus::Delivered,
                is_outgoing: false,
            },
        ];
        for m in alex_msgs {
            self.ctx.storage.insert_message(&m)?;
        }

        let _ = self.ctx.event_tx.send(EngineEvent::PeersUpdated);
        let _ = self.ctx.event_tx.send(EngineEvent::ConversationsUpdated);
        Ok(())
    }

    pub fn list_peers(&self) -> Result<Vec<Peer>> {
        self.ctx.storage.list_peers()
    }

    pub fn list_conversations(&self) -> Result<Vec<Conversation>> {
        self.ctx.storage.list_conversations()
    }

    pub fn list_messages(&self, conversation_id: &str) -> Result<Vec<ChatMessage>> {
        self.ctx.storage.list_messages(conversation_id)
    }

    pub fn mark_conversation_read(&self, conversation_id: &str) -> Result<()> {
        self.ctx.storage.clear_unread(conversation_id)?;
        let _ = self.ctx.event_tx.send(EngineEvent::ConversationsUpdated);
        Ok(())
    }

    pub async fn generate_direct_invite(&self) -> Result<String> {
        let profile = self.profile().await;
        let ts = self.tailscale_state().await;
        let ip = ts
            .self_ip()
            .map(str::to_string)
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let dns = ts.dns_name().map(str::to_string);
        InvitePayload::direct(&profile, ip, dns).encode()
    }

    pub async fn generate_group_invite(&self, group_id: &str) -> Result<String> {
        let conv = self
            .ctx
            .storage
            .get_conversation(group_id)?
            .ok_or_else(|| anyhow!("Group conversation not found"))?;
        if conv.kind != ConversationKind::Group {
            return Err(anyhow!("Conversation is not a group chat"));
        }

        let profile = self.profile().await;
        let ts = self.tailscale_state().await;
        let self_ip = ts
            .self_ip()
            .map(str::to_string)
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let self_dns = ts.dns_name().map(str::to_string);

        let mut members = vec![InviteMember {
            peer_id: profile.peer_id.clone(),
            display_name: profile.display_name.clone(),
            ed25519_public_b64: profile.ed25519_public_b64.clone(),
            tailscale_ip: self_ip.clone(),
            dns_name: self_dns.clone(),
            port: profile.listen_port,
        }];

        for pid in &conv.member_ids {
            if pid == &profile.peer_id {
                continue;
            }
            if let Some(peer) = self.ctx.storage.get_peer(pid)? {
                members.push(InviteMember::from(&peer));
            }
        }

        InvitePayload::group(&profile, self_ip, self_dns, conv.id, conv.title, members).encode()
    }

    /// One-click connect directly to a device already on your Tailscale tailnet
    /// without needing to exchange an invite code.
    pub async fn connect_by_tailscale_ip(&self, tailscale_ip: &str, port: u16) -> Result<Conversation> {
        let profile = self.profile().await;
        let addr = if tailscale_ip.contains(':') && !tailscale_ip.starts_with('[') {
            format!("[{}]:{}", tailscale_ip, port)
        } else {
            format!("{}:{}", tailscale_ip, port)
        };

        let mut stream = tokio::time::timeout(
            Duration::from_secs(4),
            tokio::net::TcpStream::connect(&addr),
        )
        .await
        .map_err(|_| anyhow!("Timed out reaching {} — make sure TinCan is open on their device.", tailscale_ip))?
        .map_err(|_| anyhow!("Couldn't connect to {} — ask them to open TinCan and try again.", tailscale_ip))?;

        let (remote_hello, mut cipher) = crate::protocol::perform_handshake(
            &mut stream,
            &self.ctx.identity,
            &profile.display_name,
            profile.listen_port,
            None,
            true,
        )
        .await?;

        if remote_hello.peer_id == profile.peer_id {
            return Err(anyhow!("That device is your own TinCan instance."));
        }

        let peer = Peer {
            peer_id: remote_hello.peer_id.clone(),
            display_name: remote_hello.display_name.clone(),
            ed25519_public_b64: remote_hello.ed25519_pub_b64.clone(),
            tailscale_ip: tailscale_ip.to_string(),
            dns_name: None,
            port: remote_hello.listen_port,
            online: true,
            last_seen: Some(Utc::now()),
        };
        self.ctx.storage.upsert_peer(&peer)?;

        let ts = self.tailscale_state().await;
        let _ = crate::protocol::send_control(
            &mut stream,
            &mut cipher,
            &ControlMessage::ProfileUpdate {
                display_name: profile.display_name.clone(),
                tailscale_ip: ts.self_ip().unwrap_or("").to_string(),
                dns_name: ts.dns_name().map(str::to_string),
                port: profile.listen_port,
            },
        )
        .await;

        let conv = ensure_direct_conversation(
            &self.ctx.storage,
            &profile.peer_id,
            &peer.peer_id,
            &peer.display_name,
        )?;

        let _ = self.ctx.event_tx.send(EngineEvent::PeersUpdated);
        let _ = self.ctx.event_tx.send(EngineEvent::ConversationsUpdated);
        Ok(conv)
    }

    pub async fn accept_invite(&self, code: &str) -> Result<Conversation> {
        let invite = InvitePayload::decode(code)?;
        let profile = self.profile().await;
        if invite.inviter.peer_id == profile.peer_id {
            return Err(anyhow!("That is your own invite code!"));
        }

        let inviter_peer = Peer {
            peer_id: invite.inviter.peer_id.clone(),
            display_name: invite.inviter.display_name.clone(),
            ed25519_public_b64: invite.inviter.ed25519_public_b64.clone(),
            tailscale_ip: invite.inviter.tailscale_ip.clone(),
            dns_name: invite.inviter.dns_name.clone(),
            port: invite.inviter.port,
            online: false,
            last_seen: None,
        };
        self.ctx.storage.upsert_peer(&inviter_peer)?;

        let ts = self.tailscale_state().await;
        let self_ip = ts
            .self_ip()
            .map(str::to_string)
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let self_dns = ts.dns_name().map(str::to_string);

        let conv = if let Some(group_id) = invite.group_id {
            let group_name = invite
                .group_name
                .unwrap_or_else(|| "Group Chat".to_string());
            let mut member_ids = vec![profile.peer_id.clone(), inviter_peer.peer_id.clone()];
            let mut all_members = vec![InviteMember {
                peer_id: profile.peer_id.clone(),
                display_name: profile.display_name.clone(),
                ed25519_public_b64: profile.ed25519_public_b64.clone(),
                tailscale_ip: self_ip.clone(),
                dns_name: self_dns.clone(),
                port: profile.listen_port,
            }];

            for m in invite.group_members {
                if m.peer_id != profile.peer_id {
                    let p = Peer {
                        peer_id: m.peer_id.clone(),
                        display_name: m.display_name.clone(),
                        ed25519_public_b64: m.ed25519_public_b64.clone(),
                        tailscale_ip: m.tailscale_ip.clone(),
                        dns_name: m.dns_name.clone(),
                        port: m.port,
                        online: false,
                        last_seen: None,
                    };
                    self.ctx.storage.upsert_peer(&p)?;
                }
                if !member_ids.contains(&m.peer_id) {
                    member_ids.push(m.peer_id.clone());
                }
                if !all_members.iter().any(|x| x.peer_id == m.peer_id) {
                    all_members.push(m);
                }
            }

            let now = Utc::now();
            let conv = Conversation {
                id: group_id.clone(),
                kind: ConversationKind::Group,
                title: group_name.clone(),
                member_ids: member_ids.clone(),
                created_at: now,
                updated_at: now,
                last_message_preview: "Joined group".into(),
                unread_count: 0,
            };
            self.ctx.storage.upsert_conversation(&conv)?;

            // Introduce ourselves to every member of the group so they add us too.
            for pid in member_ids {
                if pid == profile.peer_id {
                    continue;
                }
                let ctx = self.ctx.clone();
                let sync_msg = ControlMessage::GroupSync {
                    group_id: group_id.clone(),
                    group_name: group_name.clone(),
                    members: all_members.clone(),
                };
                let gid = group_id.clone();
                tokio::spawn(async move {
                    deliver_or_queue(ctx, pid, gid, sync_msg, None).await;
                });
            }
            conv
        } else {
            let conv = ensure_direct_conversation(
                &self.ctx.storage,
                &profile.peer_id,
                &inviter_peer.peer_id,
                &inviter_peer.display_name,
            )?;

            // Introduce ourselves to the inviter so they see our username and Tailscale IP.
            let ctx = self.ctx.clone();
            let hello_msg = ControlMessage::ProfileUpdate {
                display_name: profile.display_name.clone(),
                tailscale_ip: self_ip,
                dns_name: self_dns,
                port: profile.listen_port,
            };
            let target = inviter_peer.peer_id.clone();
            let cid = conv.id.clone();
            tokio::spawn(async move {
                deliver_or_queue(ctx, target, cid, hello_msg, None).await;
            });
            conv
        };

        let _ = self.ctx.event_tx.send(EngineEvent::PeersUpdated);
        let _ = self.ctx.event_tx.send(EngineEvent::ConversationsUpdated);
        Ok(conv)
    }

    pub async fn create_group(
        &self,
        title: &str,
        member_peer_ids: Vec<String>,
    ) -> Result<Conversation> {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("Group name cannot be empty"));
        }
        let profile = self.profile().await;
        let ts = self.tailscale_state().await;
        let self_ip = ts
            .self_ip()
            .map(str::to_string)
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let self_dns = ts.dns_name().map(str::to_string);

        let group_id = format!("grp:{}", Uuid::new_v4());
        let mut ids = vec![profile.peer_id.clone()];
        let mut members = vec![InviteMember {
            peer_id: profile.peer_id.clone(),
            display_name: profile.display_name.clone(),
            ed25519_public_b64: profile.ed25519_public_b64.clone(),
            tailscale_ip: self_ip,
            dns_name: self_dns,
            port: profile.listen_port,
        }];

        for pid in member_peer_ids {
            if pid == profile.peer_id || ids.contains(&pid) {
                continue;
            }
            if let Some(peer) = self.ctx.storage.get_peer(&pid)? {
                ids.push(pid);
                members.push(InviteMember::from(&peer));
            }
        }

        let now = Utc::now();
        let conv = Conversation {
            id: group_id.clone(),
            kind: ConversationKind::Group,
            title: trimmed.to_string(),
            member_ids: ids.clone(),
            created_at: now,
            updated_at: now,
            last_message_preview: "Group created".into(),
            unread_count: 0,
        };
        self.ctx.storage.upsert_conversation(&conv)?;

        for pid in ids {
            if pid == profile.peer_id {
                continue;
            }
            let ctx = self.ctx.clone();
            let sync_msg = ControlMessage::GroupSync {
                group_id: group_id.clone(),
                group_name: trimmed.to_string(),
                members: members.clone(),
            };
            let gid = group_id.clone();
            tokio::spawn(async move {
                deliver_or_queue(ctx, pid, gid, sync_msg, None).await;
            });
        }

        let _ = self.ctx.event_tx.send(EngineEvent::ConversationsUpdated);
        Ok(conv)
    }

    pub async fn send_text(&self, conversation_id: &str, body: &str) -> Result<ChatMessage> {
        if body.trim().is_empty() {
            return Err(anyhow!("Message cannot be empty"));
        }
        // Trim only leading/trailing blank newlines so leading spaces on line 1 (e.g. ASCII art/code) are preserved.
        let cleaned = body.trim_matches(|c| c == '\r' || c == '\n');
        let conv = self
            .ctx
            .storage
            .get_conversation(conversation_id)?
            .ok_or_else(|| anyhow!("Conversation not found"))?;
        let profile = self.profile().await;
        let now = Utc::now();
        let message_id = Uuid::new_v4().to_string();

        let chat_msg = ChatMessage {
            id: message_id.clone(),
            conversation_id: conv.id.clone(),
            sender_peer_id: profile.peer_id.clone(),
            sender_name: profile.display_name.clone(),
            body: cleaned.to_string(),
            file_offer: None,
            timestamp: now,
            delivery: DeliveryStatus::Queued,
            is_outgoing: true,
        };
        self.ctx.storage.insert_message(&chat_msg)?;
        self.ctx
            .storage
            .update_conversation_preview(&conv.id, cleaned.trim(), now)?;

        let _ = self.ctx.event_tx.send(EngineEvent::MessageReceived {
            conversation_id: conv.id.clone(),
            sender_name: None,
            preview: None,
            incoming: false,
        });
        let _ = self.ctx.event_tx.send(EngineEvent::ConversationsUpdated);

        for target_pid in &conv.member_ids {
            if target_pid == &profile.peer_id {
                continue;
            }
            let wire = match conv.kind {
                ConversationKind::Direct => ControlMessage::DirectMessage {
                    message_id: message_id.clone(),
                    body: cleaned.to_string(),
                    timestamp: now,
                },
                ConversationKind::Group => ControlMessage::GroupMessage {
                    message_id: message_id.clone(),
                    group_id: conv.id.clone(),
                    group_name: conv.title.clone(),
                    body: cleaned.to_string(),
                    timestamp: now,
                },
            };
            let ctx = self.ctx.clone();
            let pid = target_pid.clone();
            let cid = conv.id.clone();
            let mid = message_id.clone();
            tokio::spawn(async move {
                deliver_or_queue(ctx, pid, cid, wire, Some(mid)).await;
            });
        }

        Ok(chat_msg)
    }

    /// Announce an unlimited-size file to the conversation. Nothing is uploaded until each
    /// recipient chooses to download it.
    pub async fn offer_file(&self, conversation_id: &str, file_path: PathBuf) -> Result<ChatMessage> {
        let conv = self
            .ctx
            .storage
            .get_conversation(conversation_id)?
            .ok_or_else(|| anyhow!("Conversation not found"))?;
        let file_name = file_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .ok_or_else(|| anyhow!("Invalid file path"))?;

        let (file_size, blake3_hash) = hash_file_streaming(&file_path)
            .await
            .context("Failed to read file for sharing")?;

        let transfer_id = Uuid::new_v4().to_string();
        self.ctx.storage.register_hosted_file(&HostedFile {
            transfer_id: transfer_id.clone(),
            local_path: file_path.to_string_lossy().to_string(),
            file_name: file_name.clone(),
            file_size,
            blake3_hash: blake3_hash.clone(),
        })?;

        let profile = self.profile().await;
        let now = Utc::now();
        let message_id = Uuid::new_v4().to_string();
        let offer = FileOffer {
            transfer_id: transfer_id.clone(),
            file_name: file_name.clone(),
            file_size,
            blake3_hash: blake3_hash.clone(),
            sender_peer_id: profile.peer_id.clone(),
            local_path: Some(file_path.to_string_lossy().to_string()),
            status: TransferStatus::Hosting,
            bytes_transferred: file_size,
            error_message: None,
        };

        let chat_msg = ChatMessage {
            id: message_id.clone(),
            conversation_id: conv.id.clone(),
            sender_peer_id: profile.peer_id.clone(),
            sender_name: profile.display_name.clone(),
            body: format!("Shared a file: {}", file_name),
            file_offer: Some(offer),
            timestamp: now,
            delivery: DeliveryStatus::Queued,
            is_outgoing: true,
        };
        self.ctx.storage.insert_message(&chat_msg)?;
        self.ctx
            .storage
            .update_conversation_preview(&conv.id, &format!("📎 {}", file_name), now)?;

        let _ = self.ctx.event_tx.send(EngineEvent::MessageReceived {
            conversation_id: conv.id.clone(),
            sender_name: None,
            preview: None,
            incoming: false,
        });
        let _ = self.ctx.event_tx.send(EngineEvent::ConversationsUpdated);

        for target_pid in &conv.member_ids {
            if target_pid == &profile.peer_id {
                continue;
            }
            let wire = ControlMessage::FileOfferMsg {
                message_id: message_id.clone(),
                conversation_id: conv.id.clone(),
                is_group: conv.kind == ConversationKind::Group,
                group_name: if conv.kind == ConversationKind::Group {
                    Some(conv.title.clone())
                } else {
                    None
                },
                transfer_id: transfer_id.clone(),
                file_name: file_name.clone(),
                file_size,
                blake3_hash: blake3_hash.clone(),
                timestamp: now,
            };
            let ctx = self.ctx.clone();
            let pid = target_pid.clone();
            let cid = conv.id.clone();
            let mid = message_id.clone();
            tokio::spawn(async move {
                deliver_or_queue(ctx, pid, cid, wire, Some(mid)).await;
            });
        }

        Ok(chat_msg)
    }

    pub async fn download_file(&self, transfer_id: &str) -> Result<()> {
        let offer = self
            .ctx
            .storage
            .get_file_offer(transfer_id)?
            .ok_or_else(|| anyhow!("File offer not found"))?;
        let sender = self
            .ctx
            .storage
            .get_peer(&offer.sender_peer_id)?
            .ok_or_else(|| anyhow!("Sender peer not found"))?;
        let profile = self.profile().await;
        let dest_path = PathBuf::from(&profile.download_dir).join(&offer.file_name);

        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.active_downloads
            .lock()
            .await
            .insert(transfer_id.to_string(), cancel_flag.clone());

        let identity = self.ctx.identity.clone();
        let storage = self.ctx.storage.clone();
        let event_tx = self.ctx.event_tx.clone();
        let active_downloads = self.active_downloads.clone();
        let tid = transfer_id.to_string();
        let total_size = offer.file_size;

        tokio::spawn(async move {
            let res = download_file_stream(
                identity,
                profile.display_name,
                profile.listen_port,
                sender,
                tid.clone(),
                offer.file_name,
                offer.blake3_hash,
                dest_path,
                storage.clone(),
                cancel_flag,
                event_tx.clone(),
            )
            .await;

            active_downloads.lock().await.remove(&tid);
            if let Err(err) = res {
                let msg = err.to_string();
                if msg != "Download canceled" {
                    let _ = storage.update_file_offer(
                        &tid,
                        TransferStatus::Failed,
                        0,
                        None,
                        Some(msg.clone()),
                    );
                    let _ = event_tx.send(EngineEvent::TransferUpdated {
                        transfer_id: tid,
                        status: TransferStatus::Failed,
                        bytes_transferred: 0,
                        total_bytes: total_size,
                        local_path: None,
                        error: Some(msg),
                    });
                }
            }
        });

        Ok(())
    }

    pub async fn cancel_download(&self, transfer_id: &str) {
        if let Some(flag) = self.active_downloads.lock().await.get(transfer_id) {
            flag.store(true, Ordering::Relaxed);
        }
    }

    pub fn decline_file(&self, transfer_id: &str) -> Result<()> {
        if let Some(conv_id) = self.ctx.storage.update_file_offer(
            transfer_id,
            TransferStatus::Declined,
            0,
            None,
            None,
        )? {
            let _ = self.ctx.event_tx.send(EngineEvent::MessageReceived {
                conversation_id: conv_id,
                sender_name: None,
                preview: None,
                incoming: false,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn end_to_end_p2p_dm_and_opt_in_file_transfer() {
        let dir_a = tempdir().unwrap();
        let dir_b = tempdir().unwrap();

        let alice = TinCanEngine::start_with_paths(
            &dir_a.path().join("alice.db"),
            &dir_a.path().join("downloads"),
            "Alice",
            Some(0),
        )
        .await
        .unwrap();
        let bob = TinCanEngine::start_with_paths(
            &dir_b.path().join("bob.db"),
            &dir_b.path().join("downloads"),
            "Bob",
            Some(0),
        )
        .await
        .unwrap();

        // Alice generates an invite code over localhost for testing.
        let alice_profile = alice.profile().await;
        let invite_code = InvitePayload::direct(&alice_profile, "127.0.0.1".into(), None)
            .encode()
            .unwrap();

        // Bob accepts Alice's invite.
        let bob_conv = bob.accept_invite(&invite_code).await.unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;

        // Bob sends a DM to Alice.
        bob.send_text(&bob_conv.id, "Hey Alice over encrypted TinCan!")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        let alice_msgs = alice.list_messages(&bob_conv.id).unwrap();
        assert_eq!(alice_msgs.len(), 1);
        assert_eq!(alice_msgs[0].body, "Hey Alice over encrypted TinCan!");

        // Alice offers a 1.5 MiB file — Bob does NOT receive bytes until he clicks Download.
        let test_file = dir_a.path().join("big-demo.bin");
        let payload: Vec<u8> = (0..(1_500_000usize)).map(|i| (i % 251) as u8).collect();
        tokio::fs::write(&test_file, &payload).await.unwrap();

        let offer_msg = alice.offer_file(&bob_conv.id, test_file).await.unwrap();
        let transfer_id = offer_msg.file_offer.unwrap().transfer_id;
        tokio::time::sleep(Duration::from_millis(250)).await;

        // Bob sees the offer in Available state (0 bytes downloaded yet).
        let bob_msgs = bob.list_messages(&bob_conv.id).unwrap();
        let bob_offer = bob_msgs
            .iter()
            .find_map(|m| m.file_offer.as_ref())
            .expect("Bob should see file offer");
        assert_eq!(bob_offer.status, TransferStatus::Available);
        assert_eq!(bob_offer.bytes_transferred, 0);

        // Bob opts in and downloads the file.
        bob.download_file(&transfer_id).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;

        let downloaded_offer = bob.ctx.storage.get_file_offer(&transfer_id).unwrap().unwrap();
        assert_eq!(downloaded_offer.status, TransferStatus::Completed);
        let saved_path = downloaded_offer.local_path.expect("saved path");
        let downloaded_bytes = tokio::fs::read(&saved_path).await.unwrap();
        assert_eq!(downloaded_bytes, payload);
    }
}
