//! The SSH key types mm makes and accepts, and which one new keys get.

use serde::Serialize;

/// An SSH public key type mm makes or accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub enum KeyAlgorithm {
    #[serde(rename = "ssh-ed25519")]
    Ed25519,
    /// A FIDO2 security key. There is no post-quantum security key type yet.
    #[serde(rename = "sk-ssh-ed25519@openssh.com")]
    Ed25519Sk,
    /// ML-DSA-44 and Ed25519 together (draft-miller-sshm-composite-sigs):
    /// a signature holds only when both halves verify.
    #[serde(rename = "ssh-mldsa44-ed25519")]
    MlDsa44Ed25519,
}

impl KeyAlgorithm {
    /// Newest first: the order mm looks for a key file in.
    pub const ALL: [Self; 3] = [Self::MlDsa44Ed25519, Self::Ed25519, Self::Ed25519Sk];

    /// The type new keys get wherever the device and the hosts take it.
    pub const NEWEST: Self = Self::MlDsa44Ed25519;

    /// The type new keys get where the newest one cannot be used.
    pub const FALLBACK: Self = Self::Ed25519;

    #[must_use]
    pub const fn ssh_name(self) -> &'static str {
        match self {
            Self::Ed25519 => "ssh-ed25519",
            Self::Ed25519Sk => "sk-ssh-ed25519@openssh.com",
            Self::MlDsa44Ed25519 => "ssh-mldsa44-ed25519",
        }
    }

    #[must_use]
    pub fn from_ssh_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|algorithm| algorithm.ssh_name() == name)
    }

    /// What `ssh-keygen -t` takes.
    #[must_use]
    pub const fn keygen_type(self) -> &'static str {
        match self {
            Self::Ed25519 => "ed25519",
            Self::Ed25519Sk => "ed25519-sk",
            Self::MlDsa44Ed25519 => "mldsa44-ed25519",
        }
    }

    /// The part of a managed key's file name after `id_` or `agent_`.
    #[must_use]
    pub const fn file_stem(self) -> &'static str {
        match self {
            Self::Ed25519 | Self::Ed25519Sk => "ed25519",
            Self::MlDsa44Ed25519 => "mldsa44_ed25519",
        }
    }

    /// The length of a composite key in the public key blob, after the
    /// type name: the ML-DSA-44 key, then the Ed25519 key.
    #[must_use]
    pub const fn composite_key_length(self) -> Option<usize> {
        match self {
            Self::Ed25519 | Self::Ed25519Sk => None,
            Self::MlDsa44Ed25519 => Some(1312 + 32),
        }
    }

    /// The first OpenSSH release that makes and accepts the type by default.
    #[must_use]
    pub const fn openssh_since(self) -> (u32, u32) {
        match self {
            Self::Ed25519 => (6, 5),
            Self::Ed25519Sk => (8, 2),
            Self::MlDsa44Ed25519 => (10, 6),
        }
    }

    /// The first `mmd` release that accepts the type in a users file.
    #[must_use]
    pub const fn mmd_since(self) -> &'static str {
        match self {
            Self::Ed25519 | Self::Ed25519Sk => "0.1.0",
            Self::MlDsa44Ed25519 => "0.2.0",
        }
    }

    /// Whether the OpenSSH and `mmd` releases that use a key of the type
    /// have to be checked first: older ones refuse it.
    #[must_use]
    pub const fn needs_version_check(self) -> bool {
        matches!(self, Self::MlDsa44Ed25519)
    }

    #[must_use]
    pub const fn is_security_key(self) -> bool {
        matches!(self, Self::Ed25519Sk)
    }

    /// Why an OpenSSH of `version` cannot use the type, when it cannot.
    /// `what` names the side: "this device", "node 'app-1'".
    #[must_use]
    pub fn openssh_gap(self, what: &str, version: Option<(u32, u32)>) -> Option<String> {
        let (major, minor) = self.openssh_since();
        match version {
            Some(found) if found >= (major, minor) => None,
            Some((found_major, found_minor)) => Some(format!(
                "{what} runs OpenSSH {found_major}.{found_minor}, and {} keys need OpenSSH {major}.{minor} or newer",
                self.ssh_name()
            )),
            None => Some(format!(
                "mm could not tell which OpenSSH {what} runs, and {} keys need OpenSSH {major}.{minor} or newer",
                self.ssh_name()
            )),
        }
    }
}

impl std::fmt::Display for KeyAlgorithm {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.ssh_name())
    }
}

impl std::str::FromStr for KeyAlgorithm {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::from_ssh_name(value)
            .or_else(|| {
                Self::ALL
                    .into_iter()
                    .find(|algorithm| algorithm.keygen_type() == value)
            })
            .ok_or_else(|| {
                format!(
                    "'{value}' is not a key type mm makes; use {} or {}",
                    Self::NEWEST,
                    Self::FALLBACK
                )
            })
    }
}

/// How old a key may get: past `warn_after_days` mm says to rotate it, and
/// past `refuse_after_days` hosts refuse it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct KeyAgePolicy {
    pub warn_after_days: u32,
    pub refuse_after_days: u32,
}

impl KeyAgePolicy {
    pub const DEFAULT: Self = Self {
        warn_after_days: 365,
        refuse_after_days: 730,
    };

    /// The instant a key first seen at `since` stops working.
    #[must_use]
    pub const fn refused_from(self, since_unix_ms: i64) -> i64 {
        since_unix_ms.saturating_add(self.refuse_after_days as i64 * DAY_MS)
    }
}

impl Default for KeyAgePolicy {
    fn default() -> Self {
        Self::DEFAULT
    }
}

pub const DAY_MS: i64 = 86_400_000;

/// Whole days from `since` to `now`; none for a time in the future.
#[must_use]
pub fn age_days(since_unix_ms: i64, now_unix_ms: i64) -> u64 {
    u64::try_from(now_unix_ms.saturating_sub(since_unix_ms) / DAY_MS).unwrap_or(0)
}
