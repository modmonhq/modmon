//! Per-pair WireGuard pre-shared keys (PSKs): validation, non-secret
//! fingerprints, initiator election, and post-quantum KDF derivation.
//!
//! Each unordered pair of nodes `{A, B}` shares a unique 256-bit WireGuard PSK
//! for symmetric post-quantum resistance on top of WireGuard's Noise_IKpsk2
//! handshake. Raw PSK material never leaves the two nodes' `0600` key files;
//! only the 16-hex-character non-secret `psk_id` fingerprint and rotation
//! timestamp appear in state files, status reports, or logs.

use base64::Engine;
use zeroize::Zeroizing;

/// TCP port on the WireGuard mesh (`mm0`) where `mmd` listens for peer-to-peer
/// post-quantum PSK onboarding, crash-recovery queries, and scheduled rotation.
/// Protected by `MM-MESH-IN`, which only accepts traffic from configured mesh
/// peers on `mm0` and blocks public interfaces and containers.
pub const PSK_EXCHANGE_PORT: u16 = 7954;

/// Default automatic rotation cadence for pair PSKs (`7d`).
pub const DEFAULT_PSK_ROTATE_SECONDS: u64 = 7 * 24 * 60 * 60;

/// Shortest allowed automatic PSK rotation cadence (`1h`).
pub const MIN_PSK_ROTATE_SECONDS: u64 = 60 * 60;

/// Longest allowed automatic PSK rotation cadence (`365d`).
pub const MAX_PSK_ROTATE_SECONDS: u64 = 365 * 24 * 60 * 60;

/// Domain separation tag for non-secret PSK fingerprints.
const PSK_ID_DOMAIN: &[u8] = b"mm-mesh-psk-id-v1\0";

/// Domain separation tag for pair PSK derivation.
const PSK_KDF_DOMAIN: &[u8] = b"mm-mesh-psk-kdf-v1\0";

/// Validates a base64-encoded 32-byte non-zero WireGuard pre-shared key.
pub fn validate_preshared_key(key: &str) -> Result<Zeroizing<[u8; 32]>, String> {
    let trimmed = key.trim();
    if trimmed.len() != 44 {
        return Err("the WireGuard pre-shared key must be 44 base64 characters".to_owned());
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .map_err(|_| "the WireGuard pre-shared key is not valid base64".to_owned())?;
    let bytes: [u8; 32] = decoded
        .try_into()
        .map_err(|_| "the WireGuard pre-shared key must decode to 32 bytes".to_owned())?;
    if bytes.iter().all(|&byte| byte == 0) {
        return Err("the WireGuard pre-shared key must not be all zeroes".to_owned());
    }
    Ok(Zeroizing::new(bytes))
}

/// Computes a non-secret 16-hex-character identifier for a valid WireGuard PSK.
/// Returns `None` if the input is not a valid 32-byte non-zero PSK (for
/// example WireGuard's `(none)` sentinel).
#[must_use]
pub fn psk_id(key: &str) -> Option<String> {
    let bytes = validate_preshared_key(key).ok()?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(PSK_ID_DOMAIN);
    hasher.update(&*bytes);
    let hash = hasher.finalize();
    let hex = hash.to_hex();
    Some(hex.as_str()[..16].to_owned())
}

/// Deterministic initiator election for an unordered pair of nodes: the node
/// whose name sorts lexicographically first initiates onboarding and cron
/// rotation so both sides never collide.
#[must_use]
pub fn is_psk_initiator(own_node: &str, peer_node: &str) -> bool {
    own_node < peer_node
}

/// Inputs to derive a fresh 256-bit WireGuard PSK for an unordered pair of
/// peers from an ephemeral ML-KEM-768 shared secret, both peers' 32-byte
/// random nonces, and the optional previous PSK (ratcheting forward).
pub struct PskDerivation<'a> {
    pub pubkey_a: &'a str,
    pub pubkey_b: &'a str,
    pub current_psk: Option<&'a [u8; 32]>,
    pub pq_shared_secret: &'a [u8; 32],
    pub initiator_nonce: &'a [u8; 32],
    pub responder_nonce: &'a [u8; 32],
}

/// Derives a fresh 32-byte standard-base64 WireGuard PSK from hybrid
/// post-quantum exchange inputs. The public keys are sorted so both sides
/// derive identical output regardless of argument order.
#[must_use]
pub fn derive_pair_psk(input: &PskDerivation<'_>) -> Zeroizing<String> {
    let (first_pub, second_pub) = if input.pubkey_a <= input.pubkey_b {
        (input.pubkey_a, input.pubkey_b)
    } else {
        (input.pubkey_b, input.pubkey_a)
    };
    let mut hasher = blake3::Hasher::new();
    hasher.update(PSK_KDF_DOMAIN);
    hasher.update(first_pub.as_bytes());
    hasher.update(b"\0");
    hasher.update(second_pub.as_bytes());
    hasher.update(b"\0");
    if let Some(previous) = input.current_psk {
        hasher.update(b"ratchet:");
        hasher.update(previous);
    } else {
        hasher.update(b"initial:");
    }
    hasher.update(input.pq_shared_secret);
    hasher.update(input.initiator_nonce);
    hasher.update(input.responder_nonce);
    let mut raw = Zeroizing::new(*hasher.finalize().as_bytes());
    // Practically impossible, but guard against the WireGuard all-zero sentinel.
    if raw.iter().all(|&byte| byte == 0) {
        raw[0] = 1;
    }
    Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(*raw))
}

/// Whether a peer's PSK is due for automatic rotation under `rotate_every_seconds`.
#[must_use]
pub fn psk_due_for_rotation(
    rotated_at_unix_ms: Option<i64>,
    now_unix_ms: i64,
    rotate_every_seconds: u64,
) -> bool {
    let Some(rotated_at) = rotated_at_unix_ms else {
        return true;
    };
    let interval_ms = i64::try_from(rotate_every_seconds.saturating_mul(1_000)).unwrap_or(i64::MAX);
    now_unix_ms.saturating_sub(rotated_at) >= interval_ms
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_fingerprints_and_derives_symmetrically() -> Result<(), Box<dyn std::error::Error>>
    {
        let zeros = base64::engine::general_purpose::STANDARD.encode([0_u8; 32]);
        assert!(validate_preshared_key(&zeros).is_err());
        assert!(psk_id("(none)").is_none());

        let derived_ab = derive_pair_psk(&PskDerivation {
            pubkey_a: "peer-a-pub",
            pubkey_b: "peer-b-pub",
            current_psk: None,
            pq_shared_secret: &[0x11; 32],
            initiator_nonce: &[0x22; 32],
            responder_nonce: &[0x33; 32],
        });
        let derived_ba = derive_pair_psk(&PskDerivation {
            pubkey_a: "peer-b-pub",
            pubkey_b: "peer-a-pub",
            current_psk: None,
            pq_shared_secret: &[0x11; 32],
            initiator_nonce: &[0x22; 32],
            responder_nonce: &[0x33; 32],
        });
        assert_eq!(*derived_ab, *derived_ba);
        let decoded = validate_preshared_key(&derived_ab)?;
        let id = psk_id(&derived_ab).ok_or("valid id")?;
        assert_eq!(id.len(), 16);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));

        let ratcheted = derive_pair_psk(&PskDerivation {
            pubkey_a: "peer-a-pub",
            pubkey_b: "peer-b-pub",
            current_psk: Some(&*decoded),
            pq_shared_secret: &[0x11; 32],
            initiator_nonce: &[0x22; 32],
            responder_nonce: &[0x33; 32],
        });
        assert_ne!(*derived_ab, *ratcheted);
        assert!(is_psk_initiator("node-1", "node-2"));
        assert!(!is_psk_initiator("node-2", "node-1"));
        assert!(psk_due_for_rotation(None, 10_000, 3600));
        assert!(!psk_due_for_rotation(
            Some(10_000),
            10_000 + 3_599_000,
            3600
        ));
        assert!(psk_due_for_rotation(Some(10_000), 10_000 + 3_600_000, 3600));
        Ok(())
    }
}
