use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow};
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio::net::TcpStream;
use tokio::sync::broadcast;

use crate::crypto::{Identity, SessionCipher};
use crate::models::{Peer, TransferStatus};
use crate::protocol::{
    ControlMessage, DecryptedFrame, perform_handshake, recv_frame, send_control, send_file_chunk,
};
use crate::storage::Storage;

pub const CHUNK_SIZE: usize = 256 * 1024; // 256 KiB streaming chunks (unlimited file size, constant RAM)

/// Compute BLAKE3 hash of any size file using streaming reads (constant memory).
pub async fn hash_file_streaming(path: &Path) -> Result<(u64, String)> {
    let mut file = File::open(path)
        .await
        .with_context(|| format!("Failed to open file: {}", path.display()))?;
    let meta = file.metadata().await?;
    let file_size = meta.len();

    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; CHUNK_SIZE];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok((file_size, hasher.finalize().to_hex().to_string()))
}

/// Serve a requested file to a peer on an already-handshaked encrypted stream.
/// Supports resuming from `offset` and streams directly from disk with constant memory.
pub async fn serve_file_stream(
    stream: &mut TcpStream,
    cipher: &mut SessionCipher,
    storage: &Storage,
    transfer_id: &str,
    offset: u64,
) -> Result<()> {
    let Some(hosted) = storage.get_hosted_file(transfer_id)? else {
        send_control(
            stream,
            cipher,
            &ControlMessage::FileDownloadHeader {
                transfer_id: transfer_id.to_string(),
                file_name: String::new(),
                file_size: 0,
                blake3_hash: String::new(),
                accepted: false,
                error: Some("File is no longer available from sender".into()),
            },
        )
        .await?;
        return Ok(());
    };

    let mut file = match File::open(&hosted.local_path).await {
        Ok(f) => f,
        Err(err) => {
            send_control(
                stream,
                cipher,
                &ControlMessage::FileDownloadHeader {
                    transfer_id: transfer_id.to_string(),
                    file_name: hosted.file_name,
                    file_size: hosted.file_size,
                    blake3_hash: hosted.blake3_hash,
                    accepted: false,
                    error: Some(format!("Sender file missing: {}", err)),
                },
            )
            .await?;
            return Ok(());
        }
    };

    send_control(
        stream,
        cipher,
        &ControlMessage::FileDownloadHeader {
            transfer_id: hosted.transfer_id.clone(),
            file_name: hosted.file_name.clone(),
            file_size: hosted.file_size,
            blake3_hash: hosted.blake3_hash.clone(),
            accepted: true,
            error: None,
        },
    )
    .await?;

    if offset > 0 && offset < hosted.file_size {
        file.seek(SeekFrom::Start(offset)).await?;
    }

    let mut buf = vec![0u8; CHUNK_SIZE];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        send_file_chunk(stream, cipher, &buf[..n]).await?;
    }

    send_control(
        stream,
        cipher,
        &ControlMessage::FileDownloadDone {
            transfer_id: hosted.transfer_id,
        },
    )
    .await?;
    Ok(())
}

/// Download an offered file on demand directly from the sender over an E2E-encrypted stream.
/// Streams directly to disk with constant memory, supports cancel & resume, and verifies BLAKE3.
#[allow(clippy::too_many_arguments)]
pub async fn download_file_stream(
    identity: Identity,
    display_name: String,
    listen_port: u16,
    sender: Peer,
    transfer_id: String,
    expected_file_name: String,
    expected_hash: String,
    dest_path: PathBuf,
    storage: Storage,
    cancel_flag: Arc<AtomicBool>,
    event_tx: broadcast::Sender<crate::EngineEvent>,
) -> Result<PathBuf> {
    if let Some(parent) = dest_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let partial_path = PathBuf::from(format!("{}.tincan.part", dest_path.display()));
    let existing_len = tokio::fs::metadata(&partial_path)
        .await
        .map(|m| m.len())
        .unwrap_or(0);

    let addr = sender.socket_addr();
    let mut stream = TcpStream::connect(&addr)
        .await
        .with_context(|| format!("Could not reach {} at {}", sender.display_name, addr))?;

    let (_remote_hello, mut cipher) = perform_handshake(
        &mut stream,
        &identity,
        &display_name,
        listen_port,
        Some(&sender.ed25519_public_b64),
        true,
    )
    .await?;

    send_control(
        &mut stream,
        &mut cipher,
        &ControlMessage::FileDownloadRequest {
            transfer_id: transfer_id.clone(),
            offset: existing_len,
        },
    )
    .await?;

    let header = match recv_frame(&mut stream, &mut cipher).await? {
        DecryptedFrame::Control(ControlMessage::FileDownloadHeader {
            accepted,
            error,
            file_size,
            blake3_hash,
            ..
        }) => {
            if !accepted {
                return Err(anyhow!(
                    "{}",
                    error.unwrap_or_else(|| "Sender declined transfer".into())
                ));
            }
            (file_size, blake3_hash)
        }
        other => {
            return Err(anyhow!("Unexpected response to download request: {:?}", other));
        }
    };

    let (total_size, remote_hash) = header;
    let hash_to_verify = if !expected_hash.is_empty() {
        expected_hash
    } else {
        remote_hash
    };

    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .append(existing_len > 0)
        .truncate(existing_len == 0)
        .open(&partial_path)
        .await?;

    let mut received = existing_len;
    let _ = storage.update_file_offer(
        &transfer_id,
        TransferStatus::Downloading,
        received,
        None,
        None,
    );
    let _ = event_tx.send(crate::EngineEvent::TransferUpdated {
        transfer_id: transfer_id.clone(),
        status: TransferStatus::Downloading,
        bytes_transferred: received,
        total_bytes: total_size,
        local_path: None,
        error: None,
    });

    let mut last_emit = std::time::Instant::now();

    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            let _ = storage.update_file_offer(
                &transfer_id,
                TransferStatus::Canceled,
                received,
                None,
                None,
            );
            let _ = event_tx.send(crate::EngineEvent::TransferUpdated {
                transfer_id: transfer_id.clone(),
                status: TransferStatus::Canceled,
                bytes_transferred: received,
                total_bytes: total_size,
                local_path: None,
                error: None,
            });
            return Err(anyhow!("Download canceled"));
        }

        match recv_frame(&mut stream, &mut cipher).await? {
            DecryptedFrame::FileChunk(bytes) => {
                file.write_all(&bytes).await?;
                received += bytes.len() as u64;

                if last_emit.elapsed().as_millis() >= 120 || received >= total_size {
                    let _ = storage.update_file_offer(
                        &transfer_id,
                        TransferStatus::Downloading,
                        received,
                        None,
                        None,
                    );
                    let _ = event_tx.send(crate::EngineEvent::TransferUpdated {
                        transfer_id: transfer_id.clone(),
                        status: TransferStatus::Downloading,
                        bytes_transferred: received,
                        total_bytes: total_size,
                        local_path: None,
                        error: None,
                    });
                    last_emit = std::time::Instant::now();
                }
            }
            DecryptedFrame::Control(ControlMessage::FileDownloadDone { .. }) => {
                break;
            }
            other => {
                return Err(anyhow!("Unexpected frame during download: {:?}", other));
            }
        }
    }

    file.flush().await?;
    drop(file);

    // Verify full file integrity with BLAKE3 (streaming, works for any file size).
    let (_actual_size, actual_hash) = hash_file_streaming(&partial_path).await?;
    if !hash_to_verify.is_empty() && actual_hash != hash_to_verify {
        let _ = tokio::fs::remove_file(&partial_path).await;
        return Err(anyhow!(
            "Integrity check failed for {} (BLAKE3 mismatch)",
            expected_file_name
        ));
    }

    let final_path = unique_dest_path(&dest_path);
    tokio::fs::rename(&partial_path, &final_path).await?;

    let final_str = final_path.to_string_lossy().to_string();
    let _ = storage.update_file_offer(
        &transfer_id,
        TransferStatus::Completed,
        received,
        Some(final_str.clone()),
        None,
    );
    let _ = event_tx.send(crate::EngineEvent::TransferUpdated {
        transfer_id,
        status: TransferStatus::Completed,
        bytes_transferred: received,
        total_bytes: total_size,
        local_path: Some(final_str),
        error: None,
    });

    Ok(final_path)
}

fn unique_dest_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    for idx in 1..10_000 {
        let candidate = parent.join(format!("{} ({}){}", stem, idx, ext));
        if !candidate.exists() {
            return candidate;
        }
    }
    path.to_path_buf()
}
