//! Group membership changes use the same GroupSync and durable delivery queue
//! as a new group. The engine has a create API but no add-members API.
use anyhow::{Context, Result, ensure};
use chrono::Utc;
use std::path::Path;
use tincan_core::{
    TinCanEngine,
    invite::InviteMember,
    models::{Conversation, ConversationKind, DEFAULT_LISTEN_PORT},
    protocol::ControlMessage,
    storage::Storage,
};
use uuid::Uuid;

pub async fn add_members(
    engine: &TinCanEngine,
    path: &Path,
    group_id: &str,
    selected: Vec<String>,
) -> Result<Conversation> {
    let profile = engine.profile().await;
    let ts = engine.tailscale_state().await;
    let ip = ts
        .self_ip()
        .context("Connect Tailscale before adding people.")?;
    let store = Storage::open(path)?;
    let mut group = store
        .get_conversation(group_id)?
        .context("This group no longer exists.")?;
    ensure!(
        group.kind == ConversationKind::Group && group.member_ids.contains(&profile.peer_id),
        "Choose one of your groups."
    );
    let previous = group.member_ids.clone();
    for id in selected {
        if !group.member_ids.contains(&id) {
            group.member_ids.push(id);
        }
    }
    ensure!(
        group.member_ids.len() > previous.len(),
        "Select someone new to add."
    );
    let mut members = vec![InviteMember {
        peer_id: profile.peer_id.clone(),
        display_name: profile.display_name,
        ed25519_public_b64: profile.ed25519_public_b64,
        tailscale_ip: ip.to_string(),
        dns_name: ts.dns_name().map(str::to_owned),
        port: profile.listen_port,
    }];
    for id in group.member_ids.iter().filter(|id| **id != profile.peer_id) {
        members.push(InviteMember::from(
            &store
                .get_peer(id)?
                .context("A member is missing. Refresh the group and try again.")?,
        ));
    }
    let payload_json = serde_json::to_string(&ControlMessage::GroupSync {
        group_id: group.id.clone(),
        group_name: group.title.clone(),
        members,
    })?;
    // Commit the roster and all notifications together. Update just the roster
    // so a concurrent message can't lose its preview or unread count.
    let mut db = rusqlite::Connection::open(path)?;
    let tx = db.transaction()?;
    let changed = tx.execute(
        "UPDATE conversations SET member_ids_json = ?1 WHERE id = ?2 AND member_ids_json = ?3",
        rusqlite::params![
            serde_json::to_string(&group.member_ids)?,
            group.id,
            serde_json::to_string(&previous)?
        ],
    )?;
    ensure!(changed == 1, "Group membership changed. Try again.");
    for id in group.member_ids.iter().filter(|id| **id != profile.peer_id) {
        tx.execute(
            "INSERT INTO outbox (id, target_peer_id, conversation_id, payload_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                Uuid::new_v4().to_string(),
                id,
                group.id,
                payload_json,
                Utc::now().to_rfc3339()
            ],
        )?;
    }
    tx.commit()?;
    Ok(group)
}

pub async fn connect(engine: &TinCanEngine, ip: &str) -> Result<Conversation> {
    tokio::time::timeout(
        std::time::Duration::from_secs(8),
        engine.connect_by_tailscale_ip(ip, DEFAULT_LISTEN_PORT),
    )
    .await
    .context("No response. Ask them to open TinCan and try again.")?
}

pub async fn resolve(engine: &TinCanEngine, selected: Vec<String>) -> Result<Vec<String>> {
    let profile = engine.profile().await;
    let mut ids = Vec::new();
    for key in selected {
        let id = if let Some(ip) = key.strip_prefix("device:") {
            let ts = engine.tailscale_state().await;
            ensure!(
                matches!(ts, tincan_core::tailscale::TailscaleState::Connected { peers, .. }
                if peers.iter().any(|p| p.tailscale_ip == ip)),
                "Device no longer visible. Check Tailscale and try again."
            );
            connect(engine, ip)
                .await?
                .member_ids
                .into_iter()
                .find(|id| *id != profile.peer_id)
                .context("Missing peer identity.")?
        } else {
            key
        };
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

use super::{
    AppState, MainWindow, refresh_active_messages_ui, refresh_conversations_ui, refresh_peers_ui,
    show_toast,
};
use slint::{ComponentHandle, Model};
use std::sync::Arc;
use tokio::runtime::Runtime;

pub fn wire(
    ui: &MainWindow,
    engine: &Arc<TinCanEngine>,
    state: &Arc<AppState>,
    rt: &Arc<Runtime>,
    path: &Path,
) {
    let weak = ui.as_weak();
    let e = engine.clone();
    let s = state.clone();
    ui.on_begin_group(move || {
        if let Some(ui) = weak.upgrade() {
            s.selected_peer_ids.lock().unwrap().clear();
            refresh_peers_ui(&ui, &e, &s);
            ui.invoke_refresh_tailscale();
        }
    });

    let weak = ui.as_weak();
    let e = engine.clone();
    let s = state.clone();
    ui.on_toggle_peer_selected(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_flow_busy() {
            return;
        }
        let Some(peer) = ui.get_peers().row_data(index as usize) else {
            return;
        };
        let mut selected = s.selected_peer_ids.lock().unwrap();
        let id = peer.peer_id.to_string();
        if selected.contains(&id) {
            selected.retain(|other| *other != id);
        } else {
            selected.push(id);
        }
        drop(selected);
        ui.set_flow_error("".into());
        refresh_peers_ui(&ui, &e, &s);
    });

    let weak = ui.as_weak();
    let e = engine.clone();
    let s = state.clone();
    let path = path.to_owned();
    let rt = rt.clone();
    ui.on_create_group(move |name| {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_flow_busy() {
            return;
        }
        let target = ui
            .get_group_add()
            .then(|| ui.get_active_conversation_id().to_string());
        let selected = s.selected_peer_ids.lock().unwrap().clone();
        ui.set_flow_busy(true);
        ui.set_flow_error("".into());
        let weak = weak.clone();
        let e = e.clone();
        let s = s.clone();
        let path = path.clone();
        let runtime = rt.clone();
        rt.spawn(async move {
            let result = async {
                let ids = resolve(&e, selected).await?;
                if let Some(id) = &target {
                    add_members(&e, &path, id, ids).await
                } else {
                    e.create_group(&name, ids).await
                }
            }
            .await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                ui.set_flow_busy(false);
                match result {
                    Ok(conv) => {
                        *s.active_conv_id.lock().unwrap() = conv.id.clone();
                        s.selected_peer_ids.lock().unwrap().clear();
                        ui.set_active_modal("".into());
                        ui.set_group_add(false);
                        ui.set_active_conversation_id(conv.id.into());
                        refresh_conversations_ui(&ui, &e, &s);
                        refresh_active_messages_ui(&ui, &e, &s);
                        show_toast(
                            &weak,
                            &runtime,
                            if target.is_some() {
                                "Group updated"
                            } else {
                                "Group created"
                            }
                            .into(),
                        );
                    }
                    Err(err) => ui.set_flow_error(err.to_string().into()),
                }
                refresh_peers_ui(&ui, &e, &s);
            });
        });
    });
}
