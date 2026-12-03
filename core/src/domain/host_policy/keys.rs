//! The OpenSSH public keys and user names a host policy and a users file
//! name, and the host's limits on them.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::domain::key::{KeyAgePolicy, KeyAlgorithm};

/// An OpenSSH public key line, checked and fingerprinted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicKey {
    pub algorithm: String,
    pub blob: String,
    pub comment: String,
    /// `SHA256:<unpadded base64>`, as `ssh-keygen -l` prints it.
    pub fingerprint: String,
}

impl PublicKey {
    /// `<algorithm> <base64>`, without the comment.
    #[must_use]
    pub fn openssh(&self) -> String {
        format!("{} {}", self.algorithm, self.blob)
    }
}

/// Key types a user may register. ECDSA and RSA are rejected.
pub const ALLOWED_KEY_TYPES: [&str; 3] = [
    crate::domain::key::KeyAlgorithm::MlDsa44Ed25519.ssh_name(),
    crate::domain::key::KeyAlgorithm::Ed25519.ssh_name(),
    crate::domain::key::KeyAlgorithm::Ed25519Sk.ssh_name(),
];

pub fn parse_public_key(line: &str) -> Result<PublicKey, String> {
    use base64::Engine;
    use sha2::Digest;

    let mut parts = line.split_whitespace();
    let algorithm = parts.next().unwrap_or_default();
    let blob = parts.next().unwrap_or_default();
    let comment = parts.collect::<Vec<_>>().join(" ");
    if !ALLOWED_KEY_TYPES.contains(&algorithm) {
        return Err(format!(
            "key type '{algorithm}' is not allowed; use {}",
            ALLOWED_KEY_TYPES.join(", ")
        ));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(blob)
        .map_err(|_| "public key is not valid base64".to_owned())?;
    // The blob starts with its own length-prefixed algorithm name.
    let declared = bytes
        .get(..4)
        .map(|length| u32::from_be_bytes([length[0], length[1], length[2], length[3]]) as usize)
        .and_then(|length| bytes.get(4..4 + length))
        .ok_or_else(|| "public key blob is truncated".to_owned())?;
    if declared != algorithm.as_bytes() {
        return Err("public key blob does not match its key type".to_owned());
    }
    if let Some(length) = crate::domain::key::KeyAlgorithm::from_ssh_name(algorithm)
        .and_then(crate::domain::key::KeyAlgorithm::composite_key_length)
        && bytes.len() != 4 + declared.len() + 4 + length
    {
        return Err(format!("public key blob is not a {algorithm} key"));
    }
    if comment.chars().any(char::is_control) {
        return Err("public key comment contains control characters".to_owned());
    }
    let digest = sha2::Sha256::digest(&bytes);
    Ok(PublicKey {
        algorithm: algorithm.to_owned(),
        blob: blob.to_owned(),
        comment,
        fingerprint: format!(
            "SHA256:{}",
            base64::engine::general_purpose::STANDARD_NO_PAD.encode(digest)
        ),
    })
}

/// User names in the repo's `users:` key and break-glass names.
#[must_use]
pub fn valid_user_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|first| first.is_ascii_lowercase())
        && name.len() <= 63
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// `keys:` in the host policy: how long this host accepts a user's key, and
/// which key types it refuses. Break-glass keys never age out.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub struct HostKeyPolicy {
    /// Days this host accepts a user's key, counted from when it first
    /// saw the key; 730 when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refuse_after_days: Option<u32>,
    /// Key types this host refuses, such as `ssh-ed25519` once every device
    /// moved to `ssh-mldsa44-ed25519`.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub refuse_algorithms: BTreeSet<String>,
}

impl HostKeyPolicy {
    /// The ages that apply, with the defaults filled in.
    #[must_use]
    pub fn ages(&self) -> KeyAgePolicy {
        KeyAgePolicy {
            refuse_after_days: self
                .refuse_after_days
                .unwrap_or(KeyAgePolicy::DEFAULT.refuse_after_days),
            ..KeyAgePolicy::DEFAULT
        }
    }

    #[must_use]
    pub fn refuses(&self, algorithm: &str) -> bool {
        self.refuse_algorithms.contains(algorithm)
    }

    /// Whether the host refuses the key of a `<type> <base64>` line.
    #[must_use]
    pub fn refuses_key(&self, public_key: &str) -> bool {
        self.refuses(public_key.split_whitespace().next().unwrap_or_default())
    }

    /// When the host stops accepting a user's key: its own expiry, or
    /// `refuse-after-days` after the host first saw it, whichever is first.
    #[must_use]
    pub fn expiry(&self, key: &super::ReconciledKey) -> Option<i64> {
        let aged = key
            .first_seen_unix_ms
            .map(|since| self.ages().refused_from(since));
        match (key.expires_at_unix_ms, aged) {
            (Some(expires), Some(aged)) => Some(expires.min(aged)),
            (expires, aged) => expires.or(aged),
        }
    }

    /// Refuses a policy that names an unknown type, refuses every type, or
    /// refuses the type of a break-glass key: the host must stay
    /// recoverable.
    pub fn validate(&self, break_glass: &[super::BreakGlassKey]) -> Result<(), String> {
        if self.refuse_after_days == Some(0) {
            return Err("keys.refuse-after-days must be at least 1".to_owned());
        }
        for algorithm in &self.refuse_algorithms {
            if KeyAlgorithm::from_ssh_name(algorithm).is_none() {
                return Err(format!(
                    "keys.refuse-algorithms lists '{algorithm}', which is not a key type; use {}",
                    ALLOWED_KEY_TYPES.join(", ")
                ));
            }
        }
        if ALLOWED_KEY_TYPES
            .iter()
            .all(|algorithm| self.refuses(algorithm))
        {
            return Err("keys.refuse-algorithms refuses every key type".to_owned());
        }
        for entry in break_glass {
            let algorithm = entry.key.split_whitespace().next().unwrap_or_default();
            if self.refuses(algorithm) {
                return Err(format!(
                    "break-glass key '{}' is {algorithm}, which keys.refuse-algorithms refuses; replace it with a key of a type this host takes, so the host can always be recovered",
                    entry.name
                ));
            }
        }
        Ok(())
    }
}
