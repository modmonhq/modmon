//! How current this device's keys are: their type against the newest one
//! the device makes, and their age against the rotation policy.

use serde::Serialize;

use super::{KeyAgePolicy, KeyAlgorithm, ManagedKey, age_days};
use crate::domain::diagnostic::Diagnostic;

/// Where a key stands, the most pressing finding first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum KeyStanding {
    /// Past the age after which hosts refuse keys by default.
    Expired,
    /// Past the age after which mm says to rotate it.
    Aging,
    /// Of an older type than the device makes now.
    OlderType,
    Current,
}

/// One key of this device, how current it is, and what to do about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct KeyStatus {
    #[serde(flatten)]
    pub key: ManagedKey,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age_days: Option<u64>,
    pub standing: KeyStanding,
    /// The new key of a rotation in progress.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<ManagedKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub advice: Option<String>,
}

impl KeyStatus {
    #[must_use]
    pub fn new(
        key: ManagedKey,
        next: Option<ManagedKey>,
        (makes, policy): (KeyAlgorithm, KeyAgePolicy),
        now_unix_ms: i64,
    ) -> Self {
        let age = key
            .created_unix_ms
            .map(|created| age_days(created, now_unix_ms));
        let older_type = key.algorithm == KeyAlgorithm::Ed25519 && makes != key.algorithm;
        let standing = match age {
            Some(days) if days >= u64::from(policy.refuse_after_days) => KeyStanding::Expired,
            Some(days) if days >= u64::from(policy.warn_after_days) => KeyStanding::Aging,
            _ if older_type => KeyStanding::OlderType,
            _ => KeyStanding::Current,
        };
        let name = key.kind.description();
        let advice = match (&next, standing) {
            (Some(next), _) => Some(format!(
                "a rotation is in progress: the new key {} waits beside it. `mm key upgrade` says what is left and finishes it once every host takes the new key",
                next.fingerprint
            )),
            (None, KeyStanding::Expired) => Some(format!(
                "{name} is {} days old: hosts refuse keys older than {} days by default. Run `mm key upgrade`",
                age.unwrap_or_default(),
                policy.refuse_after_days
            )),
            (None, KeyStanding::Aging) => Some(format!(
                "{name} is {} days old, past the {} days after which mm asks for a new key; hosts refuse it after {} days by default. Run `mm key upgrade`",
                age.unwrap_or_default(),
                policy.warn_after_days,
                policy.refuse_after_days
            )),
            (None, KeyStanding::OlderType) => Some(format!(
                "{name} is {}, and this device makes {makes} keys now. Run `mm key upgrade` in each project: it moves the key once every host of the project takes {makes}",
                key.algorithm
            )),
            (None, KeyStanding::Current) => None,
        };
        Self {
            key,
            age_days: age,
            standing,
            next,
            advice,
        }
    }

    /// What `mm doctor` says about the key, when there is something to say.
    #[must_use]
    pub fn diagnostic(&self) -> Option<Diagnostic> {
        if self.next.is_some() {
            return None;
        }
        let advice = self.advice.clone()?;
        let help = "`mm key status` lists every key; `mm key upgrade` reviews the change before it makes it";
        Some(
            match self.standing {
                KeyStanding::Expired => Diagnostic::warning("MM_KEY_EXPIRED", advice),
                KeyStanding::Aging => Diagnostic::warning("MM_KEY_AGING", advice),
                KeyStanding::OlderType => Diagnostic::info("MM_KEY_OLDER_TYPE", advice),
                KeyStanding::Current => return None,
            }
            .with_help(help),
        )
    }
}

/// What `mm key status` reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct KeyStatusReport {
    /// The type a new key made on this device gets.
    pub makes: KeyAlgorithm,
    /// Why that is not the newest type mm knows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub newest_unavailable: Option<String>,
    /// The ages `mm` warns at and hosts refuse at unless their policy says
    /// otherwise.
    pub policy: KeyAgePolicy,
    pub keys: Vec<KeyStatus>,
}
