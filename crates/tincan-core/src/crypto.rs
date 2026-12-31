use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use hkdf::Hkdf;
use rand::RngCore;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use x25519_dalek::{EphemeralSecret, PublicKey as X25519PublicKey};

const HANDSHAKE_DOMAIN: &[u8] = b"tincan-hs-v1";

#[derive(Clone)]
pub struct Identity {
    pub peer_id: String,
    signing_key: SigningKey,
}

impl Identity {
    pub fn generate() -> Self {
        let signing_key = SigningKey::generate(&mut OsRng);
        let peer_id = derive_peer_id(signing_key.verifying_key().as_bytes());
        Self {
            peer_id,
            signing_key,
        }
    }

    pub fn from_secret_b64(secret_b64: &str) -> Result<Self> {
        let raw = URL_SAFE_NO_PAD
            .decode(secret_b64)
            .context("invalid ed25519 secret base64")?;
        let bytes: [u8; 32] = raw
            .try_into()
            .map_err(|_| anyhow!("ed25519 secret must be 32 bytes"))?;
        let signing_key = SigningKey::from_bytes(&bytes);
        let peer_id = derive_peer_id(signing_key.verifying_key().as_bytes());
        Ok(Self {
            peer_id,
            signing_key,
        })
    }

    pub fn secret_b64(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.signing_key.to_bytes())
    }

    pub fn public_b64(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.signing_key.verifying_key().as_bytes())
    }

    pub fn sign(&self, msg: &[u8]) -> [u8; 64] {
        self.signing_key.sign(msg).to_bytes()
    }
}

pub fn derive_peer_id(ed25519_pub: &[u8; 32]) -> String {
    let hash = blake3::hash(ed25519_pub);
    let bytes = hash.as_bytes();
    bytes[..16].iter().map(|b| format!("{:02x}", b)).collect()
}

pub fn verify_ed25519_public_b64(public_b64: &str) -> Result<VerifyingKey> {
    let raw = URL_SAFE_NO_PAD
        .decode(public_b64)
        .context("invalid ed25519 public key encoding")?;
    let bytes: [u8; 32] = raw
        .try_into()
        .map_err(|_| anyhow!("ed25519 public key must be 32 bytes"))?;
    VerifyingKey::from_bytes(&bytes).context("invalid ed25519 public key")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandshakeHello {
    pub peer_id: String,
    pub display_name: String,
    pub ed25519_pub_b64: String,
    pub ephemeral_x25519_b64: String,
    pub nonce_b64: String,
    pub signature_b64: String,
    pub listen_port: u16,
}

pub struct PendingHandshake {
    pub hello: HandshakeHello,
    secret: EphemeralSecret,
    nonce: [u8; 32],
}

impl PendingHandshake {
    pub fn start(identity: &Identity, display_name: &str, listen_port: u16) -> Self {
        let secret = EphemeralSecret::random_from_rng(OsRng);
        let eph_pub = X25519PublicKey::from(&secret);
        let mut nonce = [0u8; 32];
        OsRng.fill_bytes(&mut nonce);

        let transcript = build_sig_transcript(&identity.peer_id, eph_pub.as_bytes(), &nonce);
        let sig = identity.sign(&transcript);

        let hello = HandshakeHello {
            peer_id: identity.peer_id.clone(),
            display_name: display_name.to_string(),
            ed25519_pub_b64: identity.public_b64(),
            ephemeral_x25519_b64: URL_SAFE_NO_PAD.encode(eph_pub.as_bytes()),
            nonce_b64: URL_SAFE_NO_PAD.encode(nonce),
            signature_b64: URL_SAFE_NO_PAD.encode(sig),
            listen_port,
        };

        Self {
            hello,
            secret,
            nonce,
        }
    }

    pub fn finish(
        self,
        remote: &HandshakeHello,
        expected_ed25519_pub_b64: Option<&str>,
        is_initiator: bool,
    ) -> Result<SessionCipher> {
        let verifying_key = verify_ed25519_public_b64(&remote.ed25519_pub_b64)?;
        let derived_id = derive_peer_id(verifying_key.as_bytes());
        if derived_id != remote.peer_id {
            return Err(anyhow!(
                "peer_id does not match ed25519 public key (possible spoofing)"
            ));
        }

        if let Some(expected) = expected_ed25519_pub_b64 {
            if expected != remote.ed25519_pub_b64 {
                return Err(anyhow!(
                    "peer public key mismatch! Expected pinned key for {}",
                    remote.peer_id
                ));
            }
        }

        let remote_eph_bytes: [u8; 32] = URL_SAFE_NO_PAD
            .decode(&remote.ephemeral_x25519_b64)
            .context("invalid remote x25519 encoding")?
            .try_into()
            .map_err(|_| anyhow!("remote x25519 key must be 32 bytes"))?;
        let remote_nonce: [u8; 32] = URL_SAFE_NO_PAD
            .decode(&remote.nonce_b64)
            .context("invalid remote nonce encoding")?
            .try_into()
            .map_err(|_| anyhow!("remote nonce must be 32 bytes"))?;
        let sig_bytes: [u8; 64] = URL_SAFE_NO_PAD
            .decode(&remote.signature_b64)
            .context("invalid signature encoding")?
            .try_into()
            .map_err(|_| anyhow!("signature must be 64 bytes"))?;

        let transcript = build_sig_transcript(&remote.peer_id, &remote_eph_bytes, &remote_nonce);
        let signature = Signature::from_bytes(&sig_bytes);
        verifying_key
            .verify(&transcript, &signature)
            .context("handshake signature verification failed")?;

        let remote_pub = X25519PublicKey::from(remote_eph_bytes);
        let shared = self.secret.diffie_hellman(&remote_pub);

        let mut salt = Vec::with_capacity(64);
        if is_initiator {
            salt.extend_from_slice(&self.nonce);
            salt.extend_from_slice(&remote_nonce);
        } else {
            salt.extend_from_slice(&remote_nonce);
            salt.extend_from_slice(&self.nonce);
        }

        let hk = Hkdf::<Sha256>::new(Some(&salt), shared.as_bytes());
        let mut init_to_resp = [0u8; 32];
        let mut resp_to_init = [0u8; 32];
        hk.expand(b"tincan-init-to-resp-v1", &mut init_to_resp)
            .map_err(|_| anyhow!("hkdf expand failed"))?;
        hk.expand(b"tincan-resp-to-init-v1", &mut resp_to_init)
            .map_err(|_| anyhow!("hkdf expand failed"))?;

        let (tx_key, rx_key) = if is_initiator {
            (init_to_resp, resp_to_init)
        } else {
            (resp_to_init, init_to_resp)
        };

        Ok(SessionCipher::new(tx_key, rx_key))
    }
}

fn build_sig_transcript(peer_id: &str, eph_pub: &[u8; 32], nonce: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HANDSHAKE_DOMAIN.len() + peer_id.len() + 64);
    out.extend_from_slice(HANDSHAKE_DOMAIN);
    out.extend_from_slice(peer_id.as_bytes());
    out.extend_from_slice(eph_pub);
    out.extend_from_slice(nonce);
    out
}

pub struct SessionCipher {
    tx: ChaCha20Poly1305,
    rx: ChaCha20Poly1305,
    tx_counter: u64,
    rx_counter: u64,
}

impl SessionCipher {
    pub fn new(tx_key: [u8; 32], rx_key: [u8; 32]) -> Self {
        Self {
            tx: ChaCha20Poly1305::new(Key::from_slice(&tx_key)),
            rx: ChaCha20Poly1305::new(Key::from_slice(&rx_key)),
            tx_counter: 0,
            rx_counter: 0,
        }
    }

    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>> {
        let nonce_bytes = counter_nonce(self.tx_counter);
        self.tx_counter = self
            .tx_counter
            .checked_add(1)
            .ok_or_else(|| anyhow!("tx nonce counter overflow"))?;
        self.tx
            .encrypt(Nonce::from_slice(&nonce_bytes), plaintext)
            .map_err(|_| anyhow!("aead encrypt failed"))
    }

    pub fn decrypt(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>> {
        let nonce_bytes = counter_nonce(self.rx_counter);
        self.rx_counter = self
            .rx_counter
            .checked_add(1)
            .ok_or_else(|| anyhow!("rx nonce counter overflow"))?;
        self.rx
            .decrypt(Nonce::from_slice(&nonce_bytes), ciphertext)
            .map_err(|_| anyhow!("aead decrypt failed (tampered or out-of-sync frame)"))
    }
}

fn counter_nonce(counter: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&counter.to_le_bytes());
    nonce
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_and_aead_roundtrip() {
        let alice = Identity::generate();
        let bob = Identity::generate();

        let alice_hs = PendingHandshake::start(&alice, "Alice", 48721);
        let bob_hs = PendingHandshake::start(&bob, "Bob", 48722);

        let alice_hello = alice_hs.hello.clone();
        let bob_hello = bob_hs.hello.clone();

        let mut alice_cipher = alice_hs
            .finish(&bob_hello, Some(&bob.public_b64()), true)
            .unwrap();
        let mut bob_cipher = bob_hs
            .finish(&alice_hello, Some(&alice.public_b64()), false)
            .unwrap();

        let ct = alice_cipher.encrypt(b"hello over tailscale!").unwrap();
        let pt = bob_cipher.decrypt(&ct).unwrap();
        assert_eq!(pt, b"hello over tailscale!");

        let ct2 = bob_cipher.encrypt(b"reply back encrypted").unwrap();
        let pt2 = alice_cipher.decrypt(&ct2).unwrap();
        assert_eq!(pt2, b"reply back encrypted");
    }

    #[test]
    fn pinned_key_mismatch_rejected() {
        let alice = Identity::generate();
        let bob = Identity::generate();
        let mallory = Identity::generate();

        let alice_hs = PendingHandshake::start(&alice, "Alice", 48721);
        let mallory_hs = PendingHandshake::start(&mallory, "Bob", 48722);
        let res = alice_hs.finish(&mallory_hs.hello, Some(&bob.public_b64()), true);
        assert!(res.is_err());
    }
}
