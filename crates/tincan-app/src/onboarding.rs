use super::{
    AppState, MainWindow, invitations::Invitation, refresh_active_messages_ui,
    refresh_conversations_ui, refresh_peers_ui, show_toast,
};
use slint::ComponentHandle;
use std::{path::Path, sync::Arc};
use tincan_core::{TinCanEngine, tailscale::open_in_browser};
use tokio::runtime::Runtime;

fn review(ui: &MainWindow, text: &str) {
    let invite = match Invitation::parse(text) {
        Ok(i) if i.payload.inviter.peer_id != ui.get_peer_id().as_str() => i,
        Ok(_) => {
            ui.set_flow_error("This is your own invitation.".into());
            return;
        }
        Err(err) => {
            ui.set_flow_error(err.to_string().into());
            return;
        }
    };
    ui.set_join_invite_input(text.trim().into());
    ui.set_join_description(invite.description().into());
    ui.set_join_has_link(invite.network.is_some());
    ui.set_link_opened(false);
    ui.set_flow_error("".into());
    if ui.get_setup_name().is_empty() {
        ui.set_setup_name(ui.get_username());
    }
    ui.set_active_modal("review".into());
}

// Only enter "waiting" after the user has reviewed the inviter and confirmed.
// A refresh from the engine can then complete the join without another click.
pub fn wire(
    ui: &MainWindow,
    engine: &Arc<TinCanEngine>,
    state: &Arc<AppState>,
    rt: &Arc<Runtime>,
    data: &Path,
) {
    let weak = ui.as_weak();
    ui.on_accept_invite(move |input| {
        if let Some(ui) = weak.upgrade() {
            review(&ui, &input);
        }
    });

    let weak = ui.as_weak();
    let runtime = rt.clone();
    ui.on_open_network_invite(move || {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(Invitation {
            network: Some(url), ..
        }) = Invitation::parse(&ui.get_join_invite_input())
        else {
            return;
        };
        let _guard = runtime.enter();
        match open_in_browser(&url) {
            Ok(()) => {
                ui.set_link_opened(true);
                ui.set_flow_error("".into());
            }
            Err(err) => ui.set_flow_error(format!("Could not open Tailscale. {err}").into()),
        }
    });

    let weak = ui.as_weak();
    let runtime = rt.clone();
    let e = engine.clone();
    let profile_ready = data.join("name-chosen");
    ui.on_confirm_name(move || {
        let Some(ui) = weak.upgrade() else { return };
        let value = ui.get_setup_name();
        let name = value.trim();
        if name.is_empty() || name.len() > 255 || name.chars().any(char::is_control) {
            ui.set_flow_error("Choose a shorter display name without line breaks.".into());
            return;
        }
        if ui.get_username().as_str() != name {
            // Local profile write only. The engine queues broadcasts asynchronously.
            if let Err(err) = runtime.block_on(e.set_display_name(name)) {
                ui.set_flow_error(format!("Could not save your name. {err}").into());
                return;
            }
            ui.set_username(name.into());
        }
        if let Err(err) = std::fs::write(&profile_ready, b"") {
            ui.set_flow_error(format!("Could not save setup progress. {err}").into());
            return;
        }
        ui.set_flow_error("".into());
        if ui.get_active_modal() == "welcome" {
            if ui.get_tailscale_status_kind() == "connected" {
                ui.set_invite_tab(0);
                ui.set_active_modal("invite".into());
            } else {
                ui.set_active_modal("tailscale".into());
            }
        } else {
            ui.set_active_modal("waiting".into());
        }
        ui.invoke_refresh_tailscale();
    });

    let weak = ui.as_weak();
    let runtime = rt.clone();
    let e = engine.clone();
    let state = state.clone();
    ui.on_check_join(move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_active_modal() != "waiting" || ui.get_flow_busy() {
            return;
        }
        let Ok(invite) = Invitation::parse(&ui.get_join_invite_input()) else {
            return;
        };
        let mut ts = runtime.block_on(e.tailscale_state());
        // Two explicit local profiles can share a Tailscale device. It appears
        // as Self, never as a remote peer in the status response.
        if ui.get_local_preview() {
            use tincan_core::tailscale::{TailscalePeerInfo, TailscaleState};
            if let TailscaleState::Connected { self_ip, peers, .. } = &mut ts {
                peers.push(TailscalePeerInfo {
                    host_name: String::new(),
                    dns_name: String::new(),
                    tailscale_ip: self_ip.clone(),
                    online: true,
                    os: String::new(),
                    owner_name: String::new(),
                });
            }
        }
        if !invite.visible(&ts) {
            return;
        }
        if let Err(err) = invite.check_targets(&ts, &ui.get_peer_id()) {
            ui.set_flow_error(err.to_string().into());
            return;
        }
        ui.set_flow_busy(true);
        ui.set_flow_error("".into());
        let weak = weak.clone();
        let e = e.clone();
        let state = state.clone();
        let rt = runtime.clone();
        runtime.spawn(async move {
            // A second click on an old group link must not replace a newer roster.
            let existing = invite.payload.group_id.as_ref().and_then(|id| {
                e.list_conversations()
                    .ok()?
                    .into_iter()
                    .find(|c| c.id == *id)
            });
            let result = match existing {
                Some(conv) => Ok(conv),
                None => e.accept_invite(&invite.code).await,
            };
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                ui.set_flow_busy(false);
                match result {
                    Ok(conv) => {
                        *state.active_conv_id.lock().unwrap() = conv.id.clone();
                        state.search_query.lock().unwrap().clear();
                        ui.set_search_query("".into());
                        ui.set_join_invite_input("".into());
                        ui.set_setup_name("".into());
                        ui.set_group_add(false);
                        ui.set_active_modal("".into());
                        ui.set_active_conversation_id(conv.id.into());
                        refresh_conversations_ui(&ui, &e, &state);
                        refresh_peers_ui(&ui, &e, &state);
                        refresh_active_messages_ui(&ui, &e, &state);
                        show_toast(&weak, &rt, format!("Opened {}", conv.title));
                    }
                    Err(err) => {
                        ui.set_active_modal("review".into());
                        ui.set_flow_error(err.to_string().into());
                    }
                }
            });
        });
    });
}

pub fn open_link(ui: &MainWindow, text: &str) {
    ui.set_group_add(false);
    ui.set_group_code(false);
    ui.set_network_link("".into());
    ui.set_join_invite_input("".into());
    ui.set_invite_tab(2);
    ui.set_active_modal("invite".into());
    review(ui, text);
}
