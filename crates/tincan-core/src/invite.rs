use std::net::Ipv4Addr;

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

use crate::crypto::{derive_peer_id, verify_ed25519_public_b64};
use crate::models::{DEFAULT_LISTEN_PORT, LocalProfile, Peer};

pub const INVITE_PREFIX: &str = "tc-";
pub const LEGACY_INVITE_PREFIX: &str = "tincan1-";

const FLAG_GROUP: u8 = 0x01;
const FLAG_CUSTOM_PORT: u8 = 0x02;
const FLAG_IPV4: u8 = 0x04;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InviteMember {
    pub peer_id: String,
    pub display_name: String,
    pub ed25519_public_b64: String,
    pub tailscale_ip: String,
    pub dns_name: Option<String>,
    pub port: u16,
}

impl From<&Peer> for InviteMember {
    fn from(peer: &Peer) -> Self {
        Self {
            peer_id: peer.peer_id.clone(),
            display_name: peer.display_name.clone(),
            ed25519_public_b64: peer.ed25519_public_b64.clone(),
            tailscale_ip: peer.tailscale_ip.clone(),
            dns_name: peer.dns_name.clone(),
            port: peer.port,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvitePayload {
    pub v: u8,
    pub inviter: InviteMember,
    pub group_id: Option<String>,
    pub group_name: Option<String>,
    #[serde(default)]
    pub group_members: Vec<InviteMember>,
}

impl InvitePayload {
    pub fn direct(
        profile: &LocalProfile,
        tailscale_ip: String,
        dns_name: Option<String>,
    ) -> Self {
        Self {
            v: 2,
            inviter: InviteMember {
                peer_id: profile.peer_id.clone(),
                display_name: profile.display_name.clone(),
                ed25519_public_b64: profile.ed25519_public_b64.clone(),
                tailscale_ip,
                dns_name,
                port: profile.listen_port,
            },
            group_id: None,
            group_name: None,
            group_members: Vec::new(),
        }
    }

    pub fn group(
        profile: &LocalProfile,
        tailscale_ip: String,
        dns_name: Option<String>,
        group_id: String,
        group_name: String,
        members: Vec<InviteMember>,
    ) -> Self {
        Self {
            v: 2,
            inviter: InviteMember {
                peer_id: profile.peer_id.clone(),
                display_name: profile.display_name.clone(),
                ed25519_public_b64: profile.ed25519_public_b64.clone(),
                tailscale_ip,
                dns_name,
                port: profile.listen_port,
            },
            group_id: Some(group_id),
            group_name: Some(group_name),
            group_members: members,
        }
    }

    /// Encodes a compact binary invite code (`tc-...`).
    /// A typical direct invite is ~56 characters instead of ~260+.
    pub fn encode(&self) -> Result<String> {
        let mut buf = Vec::with_capacity(64);
        let is_group = self.group_id.is_some();
        let mut flags = 0u8;
        if is_group {
            flags |= FLAG_GROUP;
        }
        buf.push(flags);

        encode_member_compact(&mut buf, &self.inviter)?;

        if let Some(gid) = &self.group_id {
            write_short_str(&mut buf, gid)?;
            write_short_str(&mut buf, self.group_name.as_deref().unwrap_or("Group"))?;
            let others: Vec<&InviteMember> = self
                .group_members
                .iter()
                .filter(|m| m.peer_id != self.inviter.peer_id)
                .take(32)
                .collect();
            buf.push(others.len() as u8);
            for m in others {
                encode_member_compact(&mut buf, m)?;
            }
        }

        Ok(format!("{}{}", INVITE_PREFIX, URL_SAFE_NO_PAD.encode(buf)))
    }

    pub fn decode(code: &str) -> Result<Self> {
        let trimmed = code.trim();
        if let Some(body) = trimmed.strip_prefix(INVITE_PREFIX) {
            let raw = URL_SAFE_NO_PAD
                .decode(body)
                .context("Invite code is corrupted or incomplete")?;
            return decode_compact_v2(&raw);
        }

        if let Some(body) = trimmed.strip_prefix(LEGACY_INVITE_PREFIX) {
            let raw = URL_SAFE_NO_PAD
                .decode(body)
                .context("Invite code is corrupted or incomplete")?;
            let payload: Self =
                serde_json::from_slice(&raw).context("Invite code payload could not be parsed")?;
            validate_member(&payload.inviter)?;
            for member in &payload.group_members {
                validate_member(member)?;
            }
            return Ok(payload);
        }

        Err(anyhow!(
            "Invite code must start with '{}'",
            INVITE_PREFIX
        ))
    }
}

fn encode_member_compact(buf: &mut Vec<u8>, m: &InviteMember) -> Result<()> {
    let pub_bytes = URL_SAFE_NO_PAD
        .decode(&m.ed25519_public_b64)
        .context("invalid ed25519 key")?;
    if pub_bytes.len() != 32 {
        return Err(anyhow!("ed25519 key must be 32 bytes"));
    }

    let mut mflags = 0u8;
    if m.port != DEFAULT_LISTEN_PORT {
        mflags |= FLAG_CUSTOM_PORT;
    }
    let ipv4 = m.tailscale_ip.parse::<Ipv4Addr>().ok();
    if ipv4.is_some() {
        mflags |= FLAG_IPV4;
    }
    buf.push(mflags);

    if let Some(ip) = ipv4 {
        buf.extend_from_slice(&ip.octets());
    } else {
        let host = if !m.tailscale_ip.is_empty() {
            m.tailscale_ip.as_str()
        } else {
            m.dns_name.as_deref().unwrap_or("")
        };
        write_short_str(buf, host)?;
    }

    if m.port != DEFAULT_LISTEN_PORT {
        buf.extend_from_slice(&m.port.to_be_bytes());
    }

    buf.extend_from_slice(&pub_bytes);
    write_short_str(buf, &m.display_name)?;
    Ok(())
}

fn decode_compact_v2(raw: &[u8]) -> Result<InvitePayload> {
    let mut cur = 0usize;
    let flags = read_u8(raw, &mut cur)?;
    let is_group = (flags & FLAG_GROUP) != 0;

    let inviter = decode_member_compact(raw, &mut cur)?;
    validate_member(&inviter)?;

    if !is_group {
        return Ok(InvitePayload {
            v: 2,
            inviter,
            group_id: None,
            group_name: None,
            group_members: Vec::new(),
        });
    }

    let group_id = read_short_str(raw, &mut cur)?;
    let group_name = read_short_str(raw, &mut cur)?;
    let count = read_u8(raw, &mut cur)? as usize;
    let mut group_members = vec![inviter.clone()];
    for _ in 0..count {
        let m = decode_member_compact(raw, &mut cur)?;
        validate_member(&m)?;
        group_members.push(m);
    }

    Ok(InvitePayload {
        v: 2,
        inviter,
        group_id: Some(group_id),
        group_name: Some(group_name),
        group_members,
    })
}

fn decode_member_compact(raw: &[u8], cur: &mut usize) -> Result<InviteMember> {
    let mflags = read_u8(raw, cur)?;
    let tailscale_ip = if (mflags & FLAG_IPV4) != 0 {
        let octets = read_bytes(raw, cur, 4)?;
        Ipv4Addr::new(octets[0], octets[1], octets[2], octets[3]).to_string()
    } else {
        read_short_str(raw, cur)?
    };

    let port = if (mflags & FLAG_CUSTOM_PORT) != 0 {
        let b = read_bytes(raw, cur, 2)?;
        u16::from_be_bytes([b[0], b[1]])
    } else {
        DEFAULT_LISTEN_PORT
    };

    let pub_slice = read_bytes(raw, cur, 32)?;
    let pub_arr: [u8; 32] = pub_slice.try_into().unwrap();
    let peer_id = derive_peer_id(&pub_arr);
    let ed25519_public_b64 = URL_SAFE_NO_PAD.encode(pub_arr);
    let display_name = read_short_str(raw, cur)?;

    Ok(InviteMember {
        peer_id,
        display_name,
        ed25519_public_b64,
        tailscale_ip,
        dns_name: None,
        port,
    })
}

fn write_short_str(buf: &mut Vec<u8>, s: &str) -> Result<()> {
    let bytes = s.as_bytes();
    let len = u8::try_from(bytes.len()).map_err(|_| anyhow!("String too long for invite"))?;
    buf.push(len);
    buf.extend_from_slice(bytes);
    Ok(())
}

fn read_u8(raw: &[u8], cur: &mut usize) -> Result<u8> {
    let b = *raw.get(*cur).ok_or_else(|| anyhow!("Truncated invite code"))?;
    *cur += 1;
    Ok(b)
}

fn read_bytes<'a>(raw: &'a [u8], cur: &mut usize, n: usize) -> Result<&'a [u8]> {
    if *cur + n > raw.len() {
        return Err(anyhow!("Truncated invite code"));
    }
    let slice = &raw[*cur..*cur + n];
    *cur += n;
    Ok(slice)
}

fn read_short_str(raw: &[u8], cur: &mut usize) -> Result<String> {
    let len = read_u8(raw, cur)? as usize;
    let bytes = read_bytes(raw, cur, len)?;
    String::from_utf8(bytes.to_vec()).context("Invalid UTF-8 in invite code")
}

fn validate_member(m: &InviteMember) -> Result<()> {
    let vk = verify_ed25519_public_b64(&m.ed25519_public_b64)?;
    let expected_id = derive_peer_id(vk.as_bytes());
    if expected_id != m.peer_id {
        return Err(anyhow!(
            "Invite contains mismatched peer ID for {}",
            m.display_name
        ));
    }
    if m.tailscale_ip.trim().is_empty() && m.dns_name.as_deref().unwrap_or("").is_empty() {
        return Err(anyhow!(
            "Invite for {} has no Tailscale address",
            m.display_name
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Identity;

    #[test]
    fn direct_invite_roundtrip() {
        let id = Identity::generate();
        let profile = LocalProfile {
            peer_id: id.peer_id.clone(),
            display_name: "Jeff".into(),
            ed25519_secret_b64: id.secret_b64(),
            ed25519_public_b64: id.public_b64(),
            listen_port: 48721,
            download_dir: "/tmp".into(),
        };

        let invite = InvitePayload::direct(
            &profile,
            "100.64.10.5".into(),
            Some("jeff-pc.tailnet.ts.net".into()),
        );
        let code = invite.encode().unwrap();
        assert!(code.starts_with(INVITE_PREFIX));
        assert!(code.len() < 70, "compact invite should be short, got {} chars", code.len());

        let decoded = InvitePayload::decode(&code).unwrap();
        assert_eq!(decoded.inviter.display_name, "Jeff");
        assert_eq!(decoded.inviter.tailscale_ip, "100.64.10.5");
        assert_eq!(decoded.inviter.peer_id, id.peer_id);
        assert_eq!(decoded.inviter.port, 48721);
    }
}
