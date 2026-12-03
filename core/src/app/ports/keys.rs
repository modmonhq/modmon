use std::path::Path;

use crate::domain::error::MmError;
use crate::domain::key::{
    KeyAlgorithm, KeyPassphrase, KeyReach, KeyVaultKind, KeyVersion, ManagedKeyKind,
};

/// The vault entry of one managed key.
#[derive(Debug, Clone, Copy)]
pub struct KeyEntry<'a> {
    pub kind: ManagedKeyKind,
    /// The private key file.
    pub path: &'a Path,
    /// `SHA256:…` of the public key: what a keychain entry is named after.
    pub fingerprint: &'a str,
}

/// A place that keeps the passphrases of mm-managed keys apart from the
/// key files.
pub trait KeyVault: Send + Sync {
    fn kind(&self) -> KeyVaultKind;

    /// Whether the vault answers on this machine now. Changes nothing.
    fn available(&self) -> bool;

    /// What the user can do to make the vault answer, when it does not and
    /// there is something: a sentence that starts with a verb.
    fn remedy(&self) -> Option<String> {
        None
    }

    /// Stores `passphrase` for the key, replacing an earlier one.
    fn store(&self, entry: &KeyEntry<'_>, passphrase: &KeyPassphrase) -> Result<(), MmError>;

    /// The key's passphrase, or `None` when the vault has none for it.
    fn fetch(&self, entry: &KeyEntry<'_>) -> Result<Option<KeyPassphrase>, MmError>;

    /// Whether the vault has a passphrase for the key, without reading it
    /// into this process.
    fn contains(&self, entry: &KeyEntry<'_>) -> Result<bool, MmError>;

    /// Forgets the key's passphrase. Not an error when there is none.
    fn remove(&self, entry: &KeyEntry<'_>) -> Result<(), MmError>;
}

/// What a private key file says without its passphrase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyFileFacts {
    /// `<type> <base64> <comment>`.
    pub public_key: String,
    pub fingerprint: String,
    pub encrypted: bool,
    pub security_key: bool,
    pub algorithm: KeyAlgorithm,
    /// What mm recorded beside the key when it made it.
    pub version: Option<KeyVersion>,
    /// When the key file was last written.
    pub modified_unix_ms: Option<i64>,
}

/// How a new key is protected.
#[derive(Debug, Clone, Copy)]
pub enum NewKeyProtection<'a> {
    Passphrase(&'a KeyPassphrase),
    /// A FIDO2 security key; the user touches it when asked.
    SecurityKey,
    /// A plain key, for a machine that cannot use a passphrase unattended.
    None,
}

/// The key files themselves, made and changed by OpenSSH's own tools.
pub trait KeyFiles: Send + Sync {
    /// The key at `path`, or `None` when there is none.
    fn inspect(&self, path: &Path) -> Result<Option<KeyFileFacts>, MmError>;

    /// Why this machine cannot use a passphrase-protected key with nobody
    /// present, when it cannot.
    fn cannot_protect(&self) -> Option<String>;

    /// A new passphrase from the system's random source.
    fn new_passphrase(&self) -> Result<KeyPassphrase, MmError>;

    /// Why this machine cannot make keys of `algorithm`, when it cannot.
    fn cannot_make(&self, algorithm: KeyAlgorithm) -> Option<String>;

    /// Creates a key pair of `algorithm` at `path` and `path.pub`; a
    /// security key is always `sk-ssh-ed25519`. The private half is never
    /// written unencrypted when a passphrase is given.
    fn generate_as(
        &self,
        algorithm: KeyAlgorithm,
        path: &Path,
        comment: &str,
        protection: NewKeyProtection<'_>,
    ) -> Result<(), MmError>;

    /// `generate_as` with the fallback type.
    fn generate(
        &self,
        path: &Path,
        comment: &str,
        protection: NewKeyProtection<'_>,
    ) -> Result<(), MmError> {
        self.generate_as(KeyAlgorithm::FALLBACK, path, comment, protection)
    }

    /// Records beside the key at `path` which generation it is and when it
    /// was made.
    fn record_version(&self, path: &Path, version: &KeyVersion) -> Result<(), MmError>;

    /// Encrypts the key at `path` in place under `new`. `old` opens a key
    /// that is encrypted already. The public key does not change.
    fn encrypt(
        &self,
        path: &Path,
        old: Option<&KeyPassphrase>,
        new: &KeyPassphrase,
    ) -> Result<(), MmError>;

    /// Moves the key pair at `staged`, and what is recorded beside it, over
    /// the one at `path`.
    fn replace(&self, staged: &Path, path: &Path) -> Result<(), MmError>;

    /// Deletes the key pair at `path` and what is recorded beside it. Not an
    /// error when there is none.
    fn delete(&self, path: &Path) -> Result<(), MmError>;

    /// The public keys the key at `path` took the place of, as recorded
    /// when each was replaced, oldest first. Empty when none is recorded.
    fn replaced(&self, path: &Path) -> Result<Vec<String>, MmError>;

    /// Records `public_key` as a key the one at `path` took the place of.
    fn remember_replaced(&self, path: &Path, public_key: &str) -> Result<(), MmError>;

    /// Forgets the recorded keys. Not an error when there are none.
    fn forget_replaced(&self, path: &Path) -> Result<(), MmError>;
}

/// The connections mm keeps open to remote hosts, which were authenticated
/// with a key and outlive the command that made them.
pub trait KeptConnections: Send + Sync {
    /// Closes every one, so nothing authenticated with a key is used after
    /// the key changed.
    fn close_all(&self);
}

/// Releases the passphrase of a managed key to the code that authenticates
/// with it. The only way a passphrase leaves the vault.
pub trait KeyUnlock: Send + Sync {
    /// Whether `path` is the key this unlocks.
    fn manages(&self, path: &Path) -> bool;

    /// The passphrase of the key at `path`. Fails, naming what to run,
    /// when the vault does not release one.
    fn passphrase(&self, path: &Path) -> Result<KeyPassphrase, MmError>;
}

/// The hosts this device's keys reach from the project it runs in.
#[async_trait::async_trait]
pub trait KeyReachSource: Send + Sync {
    /// Every host of the project's remote environments, as it answered:
    /// its `mmd` and OpenSSH, and the device key it saw sign in. Never
    /// fails; a host that does not answer says why.
    async fn reach(&self) -> KeyReach;
}
