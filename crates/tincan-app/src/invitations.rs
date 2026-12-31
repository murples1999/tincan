//! A single TinCan link can carry one user-generated Tailscale invitation.
//! Never follow URLs or update contacts merely because a link was opened.
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use tincan_core::{invite::InvitePayload, tailscale::TailscaleState};

const PREFIX: &str = "tincan://join/";
pub const MAX_LINK: usize = 48 * 1024;

pub struct Invitation {
    pub code: String,
    pub network: Option<String>,
    pub payload: InvitePayload,
}

fn validate_network(link: &str) -> Result<()> {
    // Only allow user invite routes. In particular, reject userinfo, redirects,
    // arbitrary browser targets and shell metacharacters on Windows.
    let valid = [
        "https://login.tailscale.com/admin/invite/",
        "https://login.tailscale.com/invite/",
        "https://console.tailscale.com/admin/invite/",
        "https://tailscale.com/invite/",
    ]
    .iter()
    .any(|prefix| {
        link.strip_prefix(prefix).is_some_and(|token| {
            !token.is_empty()
                && token.len() <= 2048
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        })
    });
    ensure!(
        valid,
        "Paste a Tailscale user invitation from Users → Invite external users → Copy invite link."
    );
    Ok(())
}

pub fn link(code: &str, network: &str) -> Result<String> {
    ensure!(!code.is_empty(), "Wait for TinCan to generate the invite.");
    let mut link = format!("{PREFIX}{code}");
    if !network.trim().is_empty() {
        validate_network(network.trim())?;
        link.push_str("?network=");
        link.push_str(&URL_SAFE_NO_PAD.encode(network.trim()));
    }
    ensure!(link.len() <= MAX_LINK, "This invitation is too long.");
    Ok(link)
}

impl Invitation {
    pub fn parse(input: &str) -> Result<Self> {
        let input = input.trim();
        ensure!(input.len() <= MAX_LINK, "This invitation is too long.");
        let (code, network) = if let Some(rest) = input.strip_prefix(PREFIX) {
            match rest.split_once("?network=") {
                Some((code, token)) => {
                    let url = String::from_utf8(
                        URL_SAFE_NO_PAD
                            .decode(token)
                            .context("Incomplete network invitation.")?,
                    )?;
                    validate_network(&url)?;
                    (code, Some(url))
                }
                None => (rest, None),
            }
        } else if input.starts_with("https://") {
            bail!("Open the Tailscale link in your browser. Paste the TinCan link or code here.");
        } else {
            (input, None)
        };
        let payload = InvitePayload::decode(code).context(
            "This TinCan invitation looks incomplete. Copy the full link or code and try again.",
        )?;
        ensure!(
            payload.group_id.is_some() == payload.group_name.is_some()
                && (payload.group_id.is_some() || payload.group_members.is_empty()),
            "Invalid invitation."
        );
        ensure!(
            !payload.inviter.display_name.chars().any(char::is_control)
                && !payload
                    .group_name
                    .as_deref()
                    .unwrap_or("")
                    .chars()
                    .any(char::is_control),
            "Invalid invitation name."
        );
        ensure!(
            payload
                .group_id
                .as_ref()
                .is_none_or(|id| id.starts_with("grp:")),
            "Invalid group invitation."
        );
        ensure!(payload.group_members.len() <= 33, "Invalid group size.");
        Ok(Self {
            code: code.into(),
            network,
            payload,
        })
    }

    pub fn description(&self) -> String {
        let name = &self.payload.inviter.display_name;
        match &self.payload.group_name {
            Some(group) => format!("{name} invited you to {group}"),
            None => format!("Chat with {name}"),
        }
    }

    pub fn visible(&self, state: &TailscaleState) -> bool {
        matches!(state, TailscaleState::Connected { peers, .. } if peers.iter()
            .any(|peer| peer.tailscale_ip == self.payload.inviter.tailscale_ip))
    }

    pub fn check_targets(&self, state: &TailscaleState, local: &str) -> Result<()> {
        ensure!(
            self.payload.inviter.peer_id != local,
            "This is your own invite."
        );
        ensure!(
            self.visible(state),
            "The inviter’s device isn’t visible on this network yet."
        );
        let TailscaleState::Connected { peers, .. } = state else {
            bail!("Connect Tailscale first.")
        };
        // Group acceptance contacts every member. Do not let a link direct
        // TinCan to unrelated hosts, including through legacy DNS fields.
        for member in std::iter::once(&self.payload.inviter).chain(&self.payload.group_members) {
            if member.peer_id != local {
                ensure!(
                    peers.iter().any(|p| p.tailscale_ip == member.tailscale_ip) && member.port != 0,
                    "A group device is missing from this network. Ask for an updated link."
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const NETWORK: &str = "https://login.tailscale.com/admin/invite/example_123";

    fn invitation(name: &str, address: &str) -> InvitePayload {
        let id = tincan_core::crypto::Identity::generate();
        let profile = tincan_core::models::LocalProfile {
            peer_id: id.peer_id.clone(),
            display_name: name.into(),
            ed25519_secret_b64: id.secret_b64(),
            ed25519_public_b64: id.public_b64(),
            listen_port: 48721,
            download_dir: "/tmp".into(),
        };
        InvitePayload::direct(&profile, address.into(), None)
    }

    fn network() -> TailscaleState {
        TailscaleState::Connected {
            binary_path: "tailscale".into(),
            self_ip: "100.64.0.1".into(),
            dns_name: None,
            hostname: "desktop".into(),
            tailnet_name: None,
            peers: vec![tincan_core::tailscale::TailscalePeerInfo {
                host_name: "laptop".into(),
                dns_name: String::new(),
                tailscale_ip: "100.64.0.2".into(),
                online: false,
                os: "linux".into(),
                owner_name: String::new(),
            }],
        }
    }

    #[test]
    fn opens_combined_link_and_both_generations_of_bare_code() {
        let payload = invitation("Rae", "100.64.0.2");
        let code = payload.encode().unwrap();
        let combined = link(&code, NETWORK).unwrap();
        let parsed = Invitation::parse(&combined).unwrap();
        assert_eq!(parsed.code, code);
        assert_eq!(parsed.network.as_deref(), Some(NETWORK));
        assert_eq!(parsed.description(), "Chat with Rae");
        assert!(!parsed.visible(&TailscaleState::NotInstalled));
        assert!(parsed.check_targets(&network(), "me").is_ok());
        assert!(
            parsed
                .check_targets(&network(), &payload.inviter.peer_id)
                .is_err()
        );
        let legacy = format!(
            "tincan1-{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap())
        );
        for input in [link(&code, "").unwrap(), code, legacy] {
            let parsed = Invitation::parse(&input).unwrap();
            assert_eq!(parsed.network, None);
            assert_eq!(parsed.payload.inviter.peer_id, payload.inviter.peer_id);
        }
    }

    #[test]
    fn group_requires_visible_members() {
        let mut payload = invitation("Rae", "100.64.0.2");
        payload.group_name = Some("Friends".into());
        payload.group_id = Some("grp:friends".into());
        payload
            .group_members
            .push(invitation("Sam", "100.64.0.3").inviter);
        let combined = link(&payload.encode().unwrap(), NETWORK).unwrap();
        let parsed = Invitation::parse(&combined).unwrap();
        assert_eq!(parsed.description(), "Rae invited you to Friends");
        assert!(parsed.visible(&network()));
        assert!(parsed.check_targets(&network(), "me").is_err());
        assert!(
            parsed
                .check_targets(&network(), &payload.group_members[0].peer_id)
                .is_ok()
        );
    }

    #[test]
    fn rejects_untrusted_browser_targets() {
        for bad in [
            "https://login.tailscale.com.evil.org/admin/invite/a",
            "http://login.tailscale.com/admin/invite/a",
            "https://login.tailscale.com/admin/users",
            "https://login.tailscale.com/admin/invite/../x",
            "https://login.tailscale.com/admin/invite/a&cmd",
            "https://login.tailscale.com/admin/invite/",
        ] {
            assert!(link("tc-test", bad).is_err());
            assert!(
                Invitation::parse(&format!(
                    "{PREFIX}tc-test?network={}",
                    URL_SAFE_NO_PAD.encode(bad)
                ))
                .is_err()
            );
        }
        assert!(link("tc-test", NETWORK).is_ok());
        assert!(Invitation::parse("tincan://join/bad").is_err());
        assert!(Invitation::parse(&"a".repeat(MAX_LINK + 1)).is_err());
    }
}
