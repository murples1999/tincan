use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::Utc;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{RwLock, broadcast};
use tokio::time::{Duration, timeout};
use tracing::{debug, info, warn};

use crate::EngineEvent;
use crate::crypto::Identity;
use crate::models::{
    ChatMessage, Conversation, ConversationKind, DeliveryStatus, FileOffer, LocalProfile,
    OutboxEntry, Peer, TransferStatus,
};
use crate::protocol::{
    ControlMessage, DecryptedFrame, perform_handshake, recv_frame, send_control,
};
use crate::storage::Storage;
use crate::transfer::serve_file_stream;

pub fn direct_conversation_id(peer_a: &str, peer_b: &str) -> String {
    if peer_a <= peer_b {
        format!("dm:{}:{}", peer_a, peer_b)
    } else {
        format!("dm:{}:{}", peer_b, peer_a)
    }
}

pub struct NetworkContext {
    pub identity: Identity,
    pub profile: Arc<RwLock<LocalProfile>>,
    pub storage: Storage,
    pub event_tx: broadcast::Sender<EngineEvent>,
}

pub async fn start_listener(ctx: Arc<NetworkContext>, preferred_port: u16) -> Result<u16> {
    let bind_addr = format!("0.0.0.0:{}", preferred_port);
    let listener = match TcpListener::bind(&bind_addr).await {
        Ok(l) => l,
        Err(_) => {
            // Fall back to an OS-assigned port if the default port is already in use.
            TcpListener::bind("0.0.0.0:0")
                .await
                .context("bind fallback TCP listener")?
        }
    };
    let actual_port = listener.local_addr()?.port();
    {
        let mut p = ctx.profile.write().await;
        p.listen_port = actual_port;
    }
    let _ = ctx.storage.update_listen_port(actual_port);
    info!("TinCan P2P listener active on port {}", actual_port);

    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, remote_addr)) => {
                    let ctx_clone = ctx.clone();
                    tokio::spawn(async move {
                        if let Err(err) = handle_incoming(ctx_clone, stream, remote_addr).await {
                            debug!("Incoming connection from {} ended: {}", remote_addr, err);
                        }
                    });
                }
                Err(err) => {
                    warn!("TCP accept error: {}", err);
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    });

    Ok(actual_port)
}

async fn handle_incoming(
    ctx: Arc<NetworkContext>,
    mut stream: TcpStream,
    remote_addr: SocketAddr,
) -> Result<()> {
    let (display_name, listen_port) = {
        let p = ctx.profile.read().await;
        (p.display_name.clone(), p.listen_port)
    };

    let (remote_hello, mut cipher) = perform_handshake(
        &mut stream,
        &ctx.identity,
        &display_name,
        listen_port,
        None,
        false,
    )
    .await?;

    // Verify pinned key if we already know this peer.
    if let Some(existing) = ctx.storage.get_peer(&remote_hello.peer_id)? {
        if existing.ed25519_public_b64 != remote_hello.ed25519_pub_b64 {
            anyhow::bail!("Rejected peer {}: public key mismatch", remote_hello.peer_id);
        }
    }

    let remote_ip = remote_addr.ip().to_string();
    let existing_peer = ctx.storage.get_peer(&remote_hello.peer_id)?;
    let peer = Peer {
        peer_id: remote_hello.peer_id.clone(),
        display_name: remote_hello.display_name.clone(),
        ed25519_public_b64: remote_hello.ed25519_pub_b64.clone(),
        tailscale_ip: existing_peer
            .as_ref()
            .map(|p| {
                if p.tailscale_ip.is_empty() {
                    remote_ip.clone()
                } else {
                    p.tailscale_ip.clone()
                }
            })
            .unwrap_or(remote_ip),
        dns_name: existing_peer.and_then(|p| p.dns_name),
        port: remote_hello.listen_port,
        online: true,
        last_seen: Some(Utc::now()),
    };
    ctx.storage.upsert_peer(&peer)?;
    let _ = ctx.event_tx.send(EngineEvent::PeersUpdated);

    loop {
        let frame = match recv_frame(&mut stream, &mut cipher).await {
            Ok(f) => f,
            Err(_) => break,
        };

        let DecryptedFrame::Control(msg) = frame else {
            continue;
        };

        match msg {
            ControlMessage::FileDownloadRequest {
                transfer_id,
                offset,
            } => {
                serve_file_stream(&mut stream, &mut cipher, &ctx.storage, &transfer_id, offset)
                    .await?;
                break;
            }
            ControlMessage::ProfileUpdate {
                display_name,
                tailscale_ip,
                dns_name,
                port,
            } => {
                let mut updated = ctx
                    .storage
                    .get_peer(&remote_hello.peer_id)?
                    .unwrap_or_else(|| peer.clone());
                updated.display_name = display_name.clone();
                if !tailscale_ip.is_empty() {
                    updated.tailscale_ip = tailscale_ip;
                }
                if dns_name.is_some() {
                    updated.dns_name = dns_name;
                }
                updated.port = port;
                updated.online = true;
                updated.last_seen = Some(Utc::now());
                ctx.storage.upsert_peer(&updated)?;

                let dm_id = direct_conversation_id(&ctx.identity.peer_id, &updated.peer_id);
                if let Some(mut conv) = ctx.storage.get_conversation(&dm_id)? {
                    conv.title = display_name;
                    ctx.storage.upsert_conversation(&conv)?;
                }
                let _ = ctx.event_tx.send(EngineEvent::PeersUpdated);
                let _ = ctx.event_tx.send(EngineEvent::ConversationsUpdated);
            }
            ControlMessage::DirectMessage {
                message_id,
                body,
                timestamp,
            } => {
                let conv_id = direct_conversation_id(&ctx.identity.peer_id, &remote_hello.peer_id);
                ensure_direct_conversation(
                    &ctx.storage,
                    &ctx.identity.peer_id,
                    &remote_hello.peer_id,
                    &remote_hello.display_name,
                )?;

                let chat_msg = ChatMessage {
                    id: message_id.clone(),
                    conversation_id: conv_id.clone(),
                    sender_peer_id: remote_hello.peer_id.clone(),
                    sender_name: remote_hello.display_name.clone(),
                    body: body.clone(),
                    file_offer: None,
                    timestamp,
                    delivery: DeliveryStatus::Delivered,
                    is_outgoing: false,
                };
                if ctx.storage.insert_message(&chat_msg)? {
                    let _ = ctx.storage.increment_unread(&conv_id, &body, timestamp);
                    let _ = ctx.event_tx.send(EngineEvent::MessageReceived {
                        conversation_id: conv_id,
                        sender_name: Some(remote_hello.display_name.clone()),
                        preview: Some(body),
                        incoming: true,
                    });
                    let _ = ctx.event_tx.send(EngineEvent::ConversationsUpdated);
                }

                let _ = send_control(
                    &mut stream,
                    &mut cipher,
                    &ControlMessage::MessageAck { message_id },
                )
                .await;
            }
            ControlMessage::GroupSync {
                group_id,
                group_name,
                members,
            } => {
                let mut member_ids = Vec::new();
                for m in members {
                    if m.peer_id != ctx.identity.peer_id {
                        let p = Peer {
                            peer_id: m.peer_id.clone(),
                            display_name: m.display_name,
                            ed25519_public_b64: m.ed25519_public_b64,
                            tailscale_ip: m.tailscale_ip,
                            dns_name: m.dns_name,
                            port: m.port,
                            online: false,
                            last_seen: None,
                        };
                        let _ = ctx.storage.upsert_peer(&p);
                    }
                    if !member_ids.contains(&m.peer_id) {
                        member_ids.push(m.peer_id);
                    }
                }
                if !member_ids.contains(&ctx.identity.peer_id) {
                    member_ids.push(ctx.identity.peer_id.clone());
                }
                if !member_ids.contains(&remote_hello.peer_id) {
                    member_ids.push(remote_hello.peer_id.clone());
                }

                let existing = ctx.storage.get_conversation(&group_id)?;
                let now = Utc::now();
                let conv = Conversation {
                    id: group_id,
                    kind: ConversationKind::Group,
                    title: group_name,
                    member_ids,
                    created_at: existing.as_ref().map(|c| c.created_at).unwrap_or(now),
                    updated_at: existing.as_ref().map(|c| c.updated_at).unwrap_or(now),
                    last_message_preview: existing
                        .as_ref()
                        .map(|c| c.last_message_preview.clone())
                        .unwrap_or_else(|| "Joined group".into()),
                    unread_count: existing.map(|c| c.unread_count).unwrap_or(0),
                };
                ctx.storage.upsert_conversation(&conv)?;
                let _ = ctx.event_tx.send(EngineEvent::PeersUpdated);
                let _ = ctx.event_tx.send(EngineEvent::ConversationsUpdated);
            }
            ControlMessage::GroupMessage {
                message_id,
                group_id,
                group_name,
                body,
                timestamp,
            } => {
                if ctx.storage.get_conversation(&group_id)?.is_none() {
                    let conv = Conversation {
                        id: group_id.clone(),
                        kind: ConversationKind::Group,
                        title: group_name,
                        member_ids: vec![
                            ctx.identity.peer_id.clone(),
                            remote_hello.peer_id.clone(),
                        ],
                        created_at: timestamp,
                        updated_at: timestamp,
                        last_message_preview: body.clone(),
                        unread_count: 0,
                    };
                    ctx.storage.upsert_conversation(&conv)?;
                }

                let chat_msg = ChatMessage {
                    id: message_id.clone(),
                    conversation_id: group_id.clone(),
                    sender_peer_id: remote_hello.peer_id.clone(),
                    sender_name: remote_hello.display_name.clone(),
                    body: body.clone(),
                    file_offer: None,
                    timestamp,
                    delivery: DeliveryStatus::Delivered,
                    is_outgoing: false,
                };
                if ctx.storage.insert_message(&chat_msg)? {
                    let preview = format!("{}: {}", remote_hello.display_name, body);
                    let _ = ctx.storage.increment_unread(&group_id, &preview, timestamp);
                    let _ = ctx.event_tx.send(EngineEvent::MessageReceived {
                        conversation_id: group_id,
                        sender_name: Some(remote_hello.display_name.clone()),
                        preview: Some(body),
                        incoming: true,
                    });
                    let _ = ctx.event_tx.send(EngineEvent::ConversationsUpdated);
                }

                let _ = send_control(
                    &mut stream,
                    &mut cipher,
                    &ControlMessage::MessageAck { message_id },
                )
                .await;
            }
            ControlMessage::FileOfferMsg {
                message_id,
                conversation_id,
                is_group,
                group_name,
                transfer_id,
                file_name,
                file_size,
                blake3_hash,
                timestamp,
            } => {
                let conv_id = if is_group {
                    if ctx.storage.get_conversation(&conversation_id)?.is_none() {
                        let conv = Conversation {
                            id: conversation_id.clone(),
                            kind: ConversationKind::Group,
                            title: group_name.unwrap_or_else(|| "Group Chat".into()),
                            member_ids: vec![
                                ctx.identity.peer_id.clone(),
                                remote_hello.peer_id.clone(),
                            ],
                            created_at: timestamp,
                            updated_at: timestamp,
                            last_message_preview: String::new(),
                            unread_count: 0,
                        };
                        ctx.storage.upsert_conversation(&conv)?;
                    }
                    conversation_id
                } else {
                    let dm_id =
                        direct_conversation_id(&ctx.identity.peer_id, &remote_hello.peer_id);
                    ensure_direct_conversation(
                        &ctx.storage,
                        &ctx.identity.peer_id,
                        &remote_hello.peer_id,
                        &remote_hello.display_name,
                    )?;
                    dm_id
                };

                let offer = FileOffer {
                    transfer_id,
                    file_name: file_name.clone(),
                    file_size,
                    blake3_hash,
                    sender_peer_id: remote_hello.peer_id.clone(),
                    local_path: None,
                    status: TransferStatus::Available,
                    bytes_transferred: 0,
                    error_message: None,
                };
                let tid_for_event = offer.transfer_id.clone();
                let chat_msg = ChatMessage {
                    id: message_id.clone(),
                    conversation_id: conv_id.clone(),
                    sender_peer_id: remote_hello.peer_id.clone(),
                    sender_name: remote_hello.display_name.clone(),
                    body: format!("Shared a file: {}", file_name),
                    file_offer: Some(offer),
                    timestamp,
                    delivery: DeliveryStatus::Delivered,
                    is_outgoing: false,
                };
                if ctx.storage.insert_message(&chat_msg)? {
                    let preview = if crate::models::is_inline_media(&file_name, file_size) {
                        format!("Image: {}", file_name)
                    } else {
                        format!("📎 {}", file_name)
                    };
                    let _ = ctx.storage.increment_unread(&conv_id, &preview, timestamp);
                    let _ = ctx.event_tx.send(EngineEvent::FileOffered {
                        conversation_id: conv_id.clone(),
                        transfer_id: tid_for_event,
                        file_name: file_name.clone(),
                        file_size,
                    });
                    let _ = ctx.event_tx.send(EngineEvent::MessageReceived {
                        conversation_id: conv_id,
                        sender_name: Some(remote_hello.display_name.clone()),
                        preview: Some(preview),
                        incoming: true,
                    });
                    let _ = ctx.event_tx.send(EngineEvent::ConversationsUpdated);
                }

                let _ = send_control(
                    &mut stream,
                    &mut cipher,
                    &ControlMessage::MessageAck { message_id },
                )
                .await;
            }
            ControlMessage::MessageAck { message_id } => {
                let _ = ctx
                    .storage
                    .update_message_delivery(&message_id, DeliveryStatus::Delivered);
                let _ = ctx.event_tx.send(EngineEvent::ConversationsUpdated);
            }
            ControlMessage::Ping => {
                let _ = send_control(&mut stream, &mut cipher, &ControlMessage::Pong).await;
            }
            ControlMessage::Pong
            | ControlMessage::FileDownloadHeader { .. }
            | ControlMessage::FileDownloadDone { .. } => {}
        }
    }

    Ok(())
}

pub fn ensure_direct_conversation(
    storage: &Storage,
    self_peer_id: &str,
    peer_id: &str,
    peer_name: &str,
) -> Result<Conversation> {
    let conv_id = direct_conversation_id(self_peer_id, peer_id);
    if let Some(existing) = storage.get_conversation(&conv_id)? {
        return Ok(existing);
    }
    let now = Utc::now();
    let conv = Conversation {
        id: conv_id,
        kind: ConversationKind::Direct,
        title: peer_name.to_string(),
        member_ids: vec![self_peer_id.to_string(), peer_id.to_string()],
        created_at: now,
        updated_at: now,
        last_message_preview: String::new(),
        unread_count: 0,
    };
    storage.upsert_conversation(&conv)?;
    Ok(conv)
}

/// Attempt immediate encrypted delivery to a single peer. Returns Ok(true) if delivered, Ok(false)
/// if peer is unreachable (so caller can keep it in the offline outbox).
pub async fn send_control_to_peer(
    ctx: &NetworkContext,
    peer: &Peer,
    msg: &ControlMessage,
    expect_ack: bool,
) -> Result<bool> {
    let (display_name, listen_port) = {
        let p = ctx.profile.read().await;
        (p.display_name.clone(), p.listen_port)
    };

    let addr = peer.socket_addr();
    let Ok(Ok(mut stream)) = timeout(Duration::from_secs(4), TcpStream::connect(&addr)).await
    else {
        let _ = ctx.storage.set_peer_online(&peer.peer_id, false);
        return Ok(false);
    };

    let (_remote_hello, mut cipher) = match timeout(
        Duration::from_secs(4),
        perform_handshake(
            &mut stream,
            &ctx.identity,
            &display_name,
            listen_port,
            Some(&peer.ed25519_public_b64),
            true,
        ),
    )
    .await
    {
        Ok(Ok(res)) => res,
        _ => return Ok(false),
    };

    let _ = ctx.storage.set_peer_online(&peer.peer_id, true);
    send_control(&mut stream, &mut cipher, msg).await?;

    if expect_ack {
        if let Ok(Ok(DecryptedFrame::Control(ControlMessage::MessageAck { message_id }))) =
            timeout(Duration::from_secs(4), recv_frame(&mut stream, &mut cipher)).await
        {
            let _ = ctx
                .storage
                .update_message_delivery(&message_id, DeliveryStatus::Delivered);
        }
    }

    Ok(true)
}

pub async fn deliver_or_queue(
    ctx: Arc<NetworkContext>,
    target_peer_id: String,
    conversation_id: String,
    msg: ControlMessage,
    message_id: Option<String>,
) {
    let expect_ack = message_id.is_some();
    if let Ok(Some(peer)) = ctx.storage.get_peer(&target_peer_id) {
        if let Ok(true) = send_control_to_peer(&ctx, &peer, &msg, expect_ack).await {
            if let Some(mid) = &message_id {
                let _ = ctx
                    .storage
                    .update_message_delivery(mid, DeliveryStatus::Delivered);
            }
            let _ = ctx.event_tx.send(EngineEvent::PeersUpdated);
            let _ = ctx.event_tx.send(EngineEvent::MessageReceived {
                conversation_id: conversation_id.clone(),
                sender_name: None,
                preview: None,
                incoming: false,
            });
            return;
        }
    }

    // Peer is offline — persist in local outbox for automatic delivery once they reconnect.
    if let Ok(payload_json) = serde_json::to_string(&msg) {
        let entry = OutboxEntry {
            id: uuid::Uuid::new_v4().to_string(),
            target_peer_id,
            conversation_id,
            payload_json,
            created_at: Utc::now(),
        };
        let _ = ctx.storage.enqueue_outbox(&entry);
    }
}

pub async fn flush_outbox(ctx: Arc<NetworkContext>) {
    let Ok(entries) = ctx.storage.list_all_outbox() else {
        return;
    };
    for entry in entries {
        let Ok(Some(peer)) = ctx.storage.get_peer(&entry.target_peer_id) else {
            continue;
        };
        let Ok(msg) = serde_json::from_str::<ControlMessage>(&entry.payload_json) else {
            let _ = ctx.storage.remove_outbox(&entry.id);
            continue;
        };
        let msg_id = match &msg {
            ControlMessage::DirectMessage { message_id, .. }
            | ControlMessage::GroupMessage { message_id, .. }
            | ControlMessage::FileOfferMsg { message_id, .. } => Some(message_id.clone()),
            _ => None,
        };
        if let Ok(true) = send_control_to_peer(&ctx, &peer, &msg, msg_id.is_some()).await {
            let _ = ctx.storage.remove_outbox(&entry.id);
            if let Some(mid) = msg_id {
                let _ = ctx
                    .storage
                    .update_message_delivery(&mid, DeliveryStatus::Delivered);
            }
            let _ = ctx.event_tx.send(EngineEvent::MessageReceived {
                conversation_id: entry.conversation_id,
                sender_name: None,
                preview: None,
                incoming: false,
            });
            let _ = ctx.event_tx.send(EngineEvent::PeersUpdated);
        }
    }
}
