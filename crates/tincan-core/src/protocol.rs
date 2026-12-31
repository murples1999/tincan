use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::crypto::{HandshakeHello, Identity, PendingHandshake, SessionCipher};
use crate::invite::InviteMember;

pub const MAX_FRAME_LEN: usize = 4 * 1024 * 1024; // 4 MiB per encrypted frame
pub const FRAME_TAG_CONTROL: u8 = 0x01;
pub const FRAME_TAG_FILE_CHUNK: u8 = 0x02;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ControlMessage {
    ProfileUpdate {
        display_name: String,
        tailscale_ip: String,
        dns_name: Option<String>,
        port: u16,
    },
    DirectMessage {
        message_id: String,
        body: String,
        timestamp: DateTime<Utc>,
    },
    GroupSync {
        group_id: String,
        group_name: String,
        members: Vec<InviteMember>,
    },
    GroupMessage {
        message_id: String,
        group_id: String,
        group_name: String,
        body: String,
        timestamp: DateTime<Utc>,
    },
    FileOfferMsg {
        message_id: String,
        conversation_id: String,
        is_group: bool,
        group_name: Option<String>,
        transfer_id: String,
        file_name: String,
        file_size: u64,
        blake3_hash: String,
        timestamp: DateTime<Utc>,
    },
    MessageAck {
        message_id: String,
    },
    FileDownloadRequest {
        transfer_id: String,
        offset: u64,
    },
    FileDownloadHeader {
        transfer_id: String,
        file_name: String,
        file_size: u64,
        blake3_hash: String,
        accepted: bool,
        error: Option<String>,
    },
    FileDownloadDone {
        transfer_id: String,
    },
    Ping,
    Pong,
}

#[derive(Debug)]
pub enum DecryptedFrame {
    Control(ControlMessage),
    FileChunk(Vec<u8>),
}

pub async fn write_raw_frame<W: AsyncWriteExt + Unpin>(writer: &mut W, data: &[u8]) -> Result<()> {
    let len = u32::try_from(data.len()).context("frame too large")?;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(data).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_raw_frame<R: AsyncReadExt + Unpin>(reader: &mut R) -> Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_LEN {
        return Err(anyhow!("invalid frame length {}", len));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    Ok(buf)
}

pub async fn perform_handshake<S>(
    stream: &mut S,
    identity: &Identity,
    display_name: &str,
    listen_port: u16,
    expected_remote_pub_b64: Option<&str>,
    is_initiator: bool,
) -> Result<(HandshakeHello, SessionCipher)>
where
    S: AsyncReadExt + AsyncWriteExt + Unpin,
{
    let pending = PendingHandshake::start(identity, display_name, listen_port);
    let hello_bytes = serde_json::to_vec(&pending.hello)?;

    let remote_bytes = if is_initiator {
        write_raw_frame(stream, &hello_bytes).await?;
        read_raw_frame(stream).await?
    } else {
        let remote = read_raw_frame(stream).await?;
        write_raw_frame(stream, &hello_bytes).await?;
        remote
    };

    let remote_hello: HandshakeHello =
        serde_json::from_slice(&remote_bytes).context("parse remote handshake hello")?;
    let cipher = pending.finish(&remote_hello, expected_remote_pub_b64, is_initiator)?;
    Ok((remote_hello, cipher))
}

pub async fn send_control<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    cipher: &mut SessionCipher,
    msg: &ControlMessage,
) -> Result<()> {
    let json = serde_json::to_vec(msg)?;
    let mut plain = Vec::with_capacity(1 + json.len());
    plain.push(FRAME_TAG_CONTROL);
    plain.extend_from_slice(&json);
    let ct = cipher.encrypt(&plain)?;
    write_raw_frame(writer, &ct).await
}

pub async fn send_file_chunk<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    cipher: &mut SessionCipher,
    chunk: &[u8],
) -> Result<()> {
    let mut plain = Vec::with_capacity(1 + chunk.len());
    plain.push(FRAME_TAG_FILE_CHUNK);
    plain.extend_from_slice(chunk);
    let ct = cipher.encrypt(&plain)?;
    write_raw_frame(writer, &ct).await
}

pub async fn recv_frame<R: AsyncReadExt + Unpin>(
    reader: &mut R,
    cipher: &mut SessionCipher,
) -> Result<DecryptedFrame> {
    let ct = read_raw_frame(reader).await?;
    let plain = cipher.decrypt(&ct)?;
    let (&tag, rest) = plain
        .split_first()
        .ok_or_else(|| anyhow!("empty decrypted frame"))?;
    match tag {
        FRAME_TAG_CONTROL => {
            let msg: ControlMessage = serde_json::from_slice(rest)?;
            Ok(DecryptedFrame::Control(msg))
        }
        FRAME_TAG_FILE_CHUNK => Ok(DecryptedFrame::FileChunk(rest.to_vec())),
        other => Err(anyhow!("unknown frame tag 0x{:02x}", other)),
    }
}
