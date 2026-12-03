//! This device's SSH keys: created protected, older plain ones protected in
//! place, replaced and removed, with the vault entry kept in step.
//!
//! A passphrase leaves the vault in one place only, `KeyService::unlock`,
//! and only for the key the caller was built for: the device key for the
//! user's own commands, the agent key for `mm mcp serve`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::app::ports::{
    KeptConnections, KeyEntry, KeyFileFacts, KeyFiles, KeyUnlock, KeyVault, NewKeyProtection,
};
use crate::domain::diagnostic::Diagnostic;
use crate::domain::error::MmError;
use crate::domain::key::{
    KeyAgePolicy, KeyAlgorithm, KeyChange, KeyChangePlan, KeyChangeStep, KeyFindings,
    KeyPassphrase, KeyProtection, KeyStatus, KeyStatusReport, KeyVaultKind, KeyVersion, ManagedKey,
    ManagedKeyKind,
};

mod rotation;
mod upgrade;
pub use upgrade::{KeyUpgradeOutcome, KeyUpgradeService, UPGRADE_COMMAND};

/// Which vault takes the passphrase of a new or newly protected key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VaultPreference {
    /// The system keychain when it answers, else a file beside the key.
    #[default]
    Auto,
    /// The system keychain, or fail.
    Keychain,
    /// A file beside the key, and the keychain is never asked.
    File,
}

impl VaultPreference {
    /// The value of `MM_KEY_VAULT`.
    pub fn parse(value: Option<&str>) -> Result<Self, String> {
        match value.map(str::trim) {
            None | Some("" | "auto") => Ok(Self::Auto),
            Some("keychain") => Ok(Self::Keychain),
            Some("file") => Ok(Self::File),
            Some(other) => Err(format!(
                "MM_KEY_VAULT is '{other}'; use keychain, file, or leave it unset to let mm choose"
            )),
        }
    }
}

pub struct KeyServiceDependencies {
    pub files: Arc<dyn KeyFiles>,
    pub keychain: Arc<dyn KeyVault>,
    pub file_vault: Arc<dyn KeyVault>,
    pub connections: Arc<dyn KeptConnections>,
    /// `MM_HOME/identities/ssh`.
    pub directory: PathBuf,
    pub preference: VaultPreference,
    /// `<user>@<host>`, the second part of a new key's comment.
    pub owner: String,
}

/// A key after a command, and what the user should know about it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct KeyOutcome {
    #[serde(flatten)]
    pub key: ManagedKey,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// After a rotation: the fingerprint of the key this one replaced.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaced: Option<String>,
}

pub struct KeyService {
    dependencies: KeyServiceDependencies,
}

impl KeyService {
    #[must_use]
    pub fn new(dependencies: KeyServiceDependencies) -> Self {
        Self { dependencies }
    }

    /// Where the private half of the kind's key is: the file of the newest
    /// type there is.
    #[must_use]
    pub fn path(&self, kind: ManagedKeyKind) -> PathBuf {
        kind.current_path(&self.dependencies.directory, Path::is_file)
    }

    /// Where a key of `algorithm` goes, and the place its passphrase is
    /// kept under, wherever the file is meanwhile.
    fn home_path(&self, kind: ManagedKeyKind, algorithm: KeyAlgorithm) -> PathBuf {
        self.dependencies.directory.join(kind.file_name(algorithm))
    }

    /// The type a new key made here gets: the newest one this device's
    /// OpenSSH makes, and why it is not the newest mm knows.
    #[must_use]
    pub fn makes(&self) -> (KeyAlgorithm, Option<String>) {
        match self.dependencies.files.cannot_make(KeyAlgorithm::NEWEST) {
            None => (KeyAlgorithm::NEWEST, None),
            Some(gap) => (KeyAlgorithm::FALLBACK, Some(gap)),
        }
    }

    /// The key and how it is protected, or `None` when the device has none.
    pub fn key(&self, kind: ManagedKeyKind) -> Result<Option<ManagedKey>, MmError> {
        self.key_at(kind, self.path(kind))
    }

    /// The new key `mm key rotate` made beside the current one, while the
    /// rotation is not finished.
    pub fn next_key(&self, kind: ManagedKeyKind) -> Result<Option<ManagedKey>, MmError> {
        self.key_at(kind, crate::domain::key::next_key_path(&self.path(kind)))
    }

    /// The key file at `file`, of `kind`. Its passphrase is kept under the
    /// place of its type, by fingerprint, wherever the file is.
    fn key_at(&self, kind: ManagedKeyKind, file: PathBuf) -> Result<Option<ManagedKey>, MmError> {
        let Some(facts) = self.dependencies.files.inspect(&file)? else {
            return Ok(None);
        };
        let protection = self.protection(kind, &self.home_path(kind, facts.algorithm), &facts)?;
        Ok(Some(ManagedKey {
            kind,
            path: file,
            public_key: facts.public_key,
            fingerprint: facts.fingerprint,
            protection,
            algorithm: facts.algorithm,
            generation: facts.version.map_or(1, |version| version.generation),
            created_unix_ms: facts
                .version
                .map(|version| version.created_unix_ms)
                .or(facts.modified_unix_ms),
        }))
    }

    fn protection(
        &self,
        kind: ManagedKeyKind,
        path: &Path,
        facts: &KeyFileFacts,
    ) -> Result<KeyProtection, MmError> {
        if facts.security_key {
            return Ok(KeyProtection::SecurityKey);
        }
        if !facts.encrypted {
            return Ok(KeyProtection::Unprotected);
        }
        let entry = KeyEntry {
            kind,
            path,
            fingerprint: &facts.fingerprint,
        };
        let vault = self.holding_vault(&entry)?;
        Ok(if vault.contains(&entry)? {
            KeyProtection::Passphrase {
                vault: vault.kind(),
            }
        } else {
            KeyProtection::PassphraseMissing {
                vault: vault.kind(),
            }
        })
    }

    /// The vault that holds, or should hold, a key's passphrase: the file
    /// beside the key when there is one, else the keychain.
    fn holding_vault(&self, entry: &KeyEntry<'_>) -> Result<&dyn KeyVault, MmError> {
        Ok(if self.dependencies.file_vault.contains(entry)? {
            self.dependencies.file_vault.as_ref()
        } else {
            self.dependencies.keychain.as_ref()
        })
    }

    /// The vault a new passphrase goes to now.
    fn target_vault(&self) -> KeyVaultKind {
        match self.dependencies.preference {
            VaultPreference::File => KeyVaultKind::File,
            VaultPreference::Keychain => KeyVaultKind::Keychain,
            VaultPreference::Auto if self.dependencies.keychain.available() => {
                KeyVaultKind::Keychain
            }
            VaultPreference::Auto => KeyVaultKind::File,
        }
    }

    /// Stores a passphrase in `vault` and checks that it reads back, so a
    /// vault that silently drops it never ends up guarding a key.
    fn store_in(
        &self,
        vault: KeyVaultKind,
        entry: &KeyEntry<'_>,
        passphrase: &KeyPassphrase,
    ) -> Result<(), MmError> {
        let (chosen, other) = match vault {
            KeyVaultKind::Keychain => (&self.dependencies.keychain, &self.dependencies.file_vault),
            KeyVaultKind::File => (&self.dependencies.file_vault, &self.dependencies.keychain),
        };
        chosen.store(entry, passphrase)?;
        if chosen.fetch(entry)?.as_ref() != Some(passphrase) {
            if let Err(error) = chosen.remove(entry) {
                tracing::debug!(%error, "could not remove a passphrase that did not read back");
            }
            return Err(MmError::Secret {
                message: format!(
                    "{} did not return the passphrase it was given for {}",
                    vault.description(),
                    entry.kind.description()
                ),
            });
        }
        // One vault per key: a passphrase left in the other would be stale.
        if let Err(error) = other.remove(entry) {
            tracing::debug!(%error, "could not remove a key's entry in the other vault");
        }
        Ok(())
    }

    /// Stores the passphrase of a new key where the preference says, and
    /// says so when that is not the keychain.
    fn store_new(
        &self,
        entry: &KeyEntry<'_>,
        passphrase: &KeyPassphrase,
    ) -> Result<(KeyVaultKind, Option<String>), MmError> {
        let in_file = |reason: String| {
            self.store_in(KeyVaultKind::File, entry, passphrase)?;
            Ok((
                KeyVaultKind::File,
                Some(format!(
                    "{reason}, so the passphrase is in a file beside the key. That stops the key file being used on its own; it does not stop a program that reads both files. Where a keychain is available, `mm key protect` moves it there"
                )),
            ))
        };
        match self.target_vault() {
            KeyVaultKind::File if self.dependencies.preference == VaultPreference::File => {
                self.store_in(KeyVaultKind::File, entry, passphrase)?;
                Ok((KeyVaultKind::File, None))
            }
            KeyVaultKind::File => in_file(match self.dependencies.keychain.remedy() {
                Some(remedy) => format!("mm cannot reach a system keychain here ({remedy})"),
                None => "This machine has no system keychain".to_owned(),
            }),
            KeyVaultKind::Keychain => {
                match self.store_in(KeyVaultKind::Keychain, entry, passphrase) {
                    Ok(()) => Ok((KeyVaultKind::Keychain, None)),
                    Err(error) if self.dependencies.preference == VaultPreference::Auto => in_file(
                        format!("The system keychain did not take the passphrase ({error})"),
                    ),
                    Err(error) => Err(error),
                }
            }
        }
    }

    /// Creates a key of the newest type this device makes. It is encrypted
    /// from the first byte written, under a passphrase that goes to the
    /// vault.
    pub fn create(&self, kind: ManagedKeyKind, security_key: bool) -> Result<KeyOutcome, MmError> {
        self.create_as(kind, security_key, None)
    }

    /// Creates a key of `algorithm`, or of the newest type this device
    /// makes.
    pub fn create_as(
        &self,
        kind: ManagedKeyKind,
        security_key: bool,
        algorithm: Option<KeyAlgorithm>,
    ) -> Result<KeyOutcome, MmError> {
        if let Some(existing) = self.key(kind)? {
            return Err(MmError::Environment {
                message: format!(
                    "{} already exists; `mm key show{}` prints it, `mm key rotate{}` replaces it",
                    existing.path.display(),
                    kind.flag(),
                    kind.flag()
                ),
            });
        }
        let algorithm = if security_key {
            KeyAlgorithm::Ed25519Sk
        } else {
            algorithm.unwrap_or_else(|| self.makes().0)
        };
        let path = self.home_path(kind, algorithm);
        let notes = self.generate(kind, &path, (algorithm, security_key), 1)?;
        self.dependencies.connections.close_all();
        self.outcome(kind, notes)
    }

    /// Generates a key of `algorithm` at `staged`, records its generation,
    /// and puts its passphrase in the vault under the place of its type.
    fn generate(
        &self,
        kind: ManagedKeyKind,
        staged: &Path,
        (algorithm, security_key): (KeyAlgorithm, bool),
        generation: u32,
    ) -> Result<Vec<String>, MmError> {
        let files = &self.dependencies.files;
        let comment = format!("{}:{}", kind.comment_prefix(), self.dependencies.owner);
        let made = if security_key {
            files.generate_as(algorithm, staged, &comment, NewKeyProtection::SecurityKey)?;
            Vec::new()
        } else if let Some(reason) = files.cannot_protect() {
            files.generate_as(algorithm, staged, &comment, NewKeyProtection::None)?;
            vec![format!(
                "This key is a plain private key, because mm cannot protect it here: {reason}. Anything running as you can use or copy it. After upgrading, run `mm key protect`"
            )]
        } else {
            let passphrase = files.new_passphrase()?;
            files.generate_as(
                algorithm,
                staged,
                &comment,
                NewKeyProtection::Passphrase(&passphrase),
            )?;
            let home = self.home_path(kind, algorithm);
            let stored = self.facts(staged).and_then(|facts| {
                self.store_new(
                    &KeyEntry {
                        kind,
                        path: &home,
                        fingerprint: &facts.fingerprint,
                    },
                    &passphrase,
                )
            });
            match stored {
                Ok((_, note)) => note.into_iter().collect(),
                Err(error) => {
                    if let Err(cleanup) = files.delete(staged) {
                        tracing::warn!(%cleanup, "could not remove a key whose passphrase was not stored");
                    }
                    return Err(error);
                }
            }
        };
        let version = KeyVersion {
            generation,
            created_unix_ms: now_unix_ms(),
        };
        if let Err(error) = files.record_version(staged, &version) {
            tracing::warn!(%error, "could not record the version of a new key");
        }
        Ok(made)
    }

    fn facts(&self, path: &Path) -> Result<KeyFileFacts, MmError> {
        self.dependencies
            .files
            .inspect(path)?
            .ok_or_else(|| MmError::State {
                message: format!("ssh-keygen wrote no key at {}", path.display()),
            })
    }

    fn outcome(&self, kind: ManagedKeyKind, notes: Vec<String>) -> Result<KeyOutcome, MmError> {
        let key = self.key(kind)?.ok_or_else(|| MmError::State {
            message: format!("{} is gone", self.path(kind).display()),
        })?;
        Ok(KeyOutcome {
            key,
            notes,
            replaced: None,
        })
    }

    fn existing(&self, kind: ManagedKeyKind) -> Result<ManagedKey, MmError> {
        self.key(kind)?.ok_or_else(|| MmError::Environment {
            message: format!(
                "this device has no {} yet; run `mm key create{}`",
                match kind {
                    ManagedKeyKind::Device => "mm key",
                    ManagedKeyKind::Agent => "agent key",
                },
                kind.flag()
            ),
        })
    }

    /// What `mm key protect` would do: every plain key is encrypted in
    /// place, and a passphrase in a file moves to the keychain when one
    /// answers.
    pub fn protect_plan(&self) -> Result<KeyChangePlan, MmError> {
        let target = self.target_vault();
        let mut steps = Vec::new();
        for kind in ManagedKeyKind::ALL {
            let Some(key) = self.key(kind)? else {
                continue;
            };
            let change = match key.protection {
                KeyProtection::Unprotected => KeyChange::Encrypt,
                KeyProtection::Passphrase {
                    vault: KeyVaultKind::File,
                } if target == KeyVaultKind::Keychain => KeyChange::MoveToKeychain,
                _ => continue,
            };
            steps.push(KeyChangeStep {
                kind,
                fingerprint: key.fingerprint,
                change,
                algorithm: None,
                vault: Some(target),
                keeps_access: true,
            });
        }
        if steps.iter().any(|step| step.change == KeyChange::Encrypt)
            && let Some(reason) = self.dependencies.files.cannot_protect()
        {
            return Err(MmError::Environment {
                message: format!("mm cannot protect a key on this machine: {reason}"),
            });
        }
        Ok(KeyChangePlan::new(steps))
    }

    /// Applies a reviewed `protect_plan`. Public keys do not change, so no
    /// host has to learn anything.
    pub fn protect(&self, reviewed: &str) -> Result<Vec<ManagedKey>, MmError> {
        let plan = self.protect_plan()?;
        plan.check(reviewed, "mm key protect")
            .map_err(|message| MmError::Security { message })?;
        for step in &plan.steps {
            let path = self.existing(step.kind)?.path;
            let entry = KeyEntry {
                kind: step.kind,
                path: &path,
                fingerprint: &step.fingerprint,
            };
            let vault = step.vault.unwrap_or(KeyVaultKind::File);
            match step.change {
                KeyChange::Encrypt => self.encrypt(&entry, vault)?,
                KeyChange::MoveToKeychain => {
                    let passphrase =
                        self.dependencies.file_vault.fetch(&entry)?.ok_or_else(|| {
                            MmError::State {
                                message: format!(
                                    "the passphrase file of {} is gone",
                                    step.kind.description()
                                ),
                            }
                        })?;
                    self.store_in(vault, &entry, &passphrase)?;
                }
                KeyChange::Replace | KeyChange::Stage | KeyChange::Finish | KeyChange::Remove => {}
            }
        }
        self.dependencies.connections.close_all();
        plan.steps
            .iter()
            .map(|step| self.existing(step.kind))
            .collect()
    }

    /// Encrypts a plain key in place. The passphrase is in the vault
    /// before the key needs it, so a failure between the two steps never
    /// leaves a key nobody can open.
    fn encrypt(&self, entry: &KeyEntry<'_>, vault: KeyVaultKind) -> Result<(), MmError> {
        let passphrase = self.dependencies.files.new_passphrase()?;
        self.store_in(vault, entry, &passphrase)?;
        if let Err(error) = self
            .dependencies
            .files
            .encrypt(entry.path, None, &passphrase)
        {
            for vault in [&self.dependencies.keychain, &self.dependencies.file_vault] {
                if let Err(cleanup) = vault.remove(entry) {
                    tracing::debug!(%cleanup, "could not remove the passphrase of a key that stayed plain");
                }
            }
            return Err(error);
        }
        Ok(())
    }

    /// What `mm key remove` would do.
    pub fn remove_plan(&self, kind: ManagedKeyKind) -> Result<KeyChangePlan, MmError> {
        let key = self.existing(kind)?;
        Ok(KeyChangePlan::new(vec![KeyChangeStep {
            kind,
            fingerprint: key.fingerprint,
            change: KeyChange::Remove,
            algorithm: None,
            vault: None,
            keeps_access: false,
        }]))
    }

    /// Deletes a key and its passphrase.
    pub fn remove(&self, kind: ManagedKeyKind, reviewed: &str) -> Result<ManagedKey, MmError> {
        let command = format!("mm key remove{}", kind.flag());
        self.remove_plan(kind)?
            .check(reviewed, &command)
            .map_err(|message| MmError::Security { message })?;
        let key = self.existing(kind)?;
        self.dependencies.connections.close_all();
        self.dependencies.files.delete(&key.path)?;
        self.forget(&KeyEntry {
            kind,
            path: &self.home_path(kind, key.algorithm),
            fingerprint: &key.fingerprint,
        });
        Ok(key)
    }

    /// Removes a key's passphrase from both vaults. A vault that does not
    /// answer keeps its entry, which opens nothing once the key is gone.
    fn forget(&self, entry: &KeyEntry<'_>) {
        for vault in [&self.dependencies.keychain, &self.dependencies.file_vault] {
            if let Err(error) = vault.remove(entry) {
                tracing::warn!(
                    %error,
                    fingerprint = entry.fingerprint,
                    "could not remove a key's passphrase from {}",
                    vault.kind().description()
                );
            }
        }
    }

    /// What `mm doctor` reports about this device's keys.
    pub fn diagnostics(&self) -> Result<Vec<Diagnostic>, MmError> {
        let mut keys = Vec::new();
        for kind in ManagedKeyKind::ALL {
            keys.extend(self.key(kind)?);
        }
        let in_file = keys.iter().any(|key| {
            key.protection
                == KeyProtection::Passphrase {
                    vault: KeyVaultKind::File,
                }
        });
        let unprotected = keys
            .iter()
            .any(|key| key.protection == KeyProtection::Unprotected);
        let cannot_protect = unprotected
            .then(|| self.dependencies.files.cannot_protect())
            .flatten();
        // The keychain is asked only when the answer changes a finding.
        let file_chosen = self.dependencies.preference == VaultPreference::File;
        let ask = in_file && !file_chosen;
        let keychain_remedy = ask.then(|| self.dependencies.keychain.remedy()).flatten();
        let mut found = KeyFindings {
            keys: &keys,
            keychain_available: ask && self.dependencies.keychain.available(),
            keychain_remedy: keychain_remedy.as_deref(),
            file_chosen,
            cannot_protect: cannot_protect.as_deref(),
        }
        .diagnostics();
        for kind in ManagedKeyKind::ALL {
            if let Some(next) = self.next_key(kind)? {
                found.push(
                    Diagnostic::warning(
                        "MM_KEY_ROTATION_PENDING",
                        format!(
                            "a rotation of {} is not finished: mm offers the new key {} and the old one",
                            kind.description(),
                            next.fingerprint
                        ),
                    )
                    .with_help(format!(
                        "Run `mm team join{flag}` in each project, commit, and run `mm team sync`; then `mm key upgrade` checks that the hosts take the new key and drops the old one",
                        flag = kind.flag()
                    )),
                );
            }
        }
        found.extend(self.status()?.keys.iter().filter_map(KeyStatus::diagnostic));
        Ok(found)
    }

    /// What `mm key status` reports: each key's type, generation and age
    /// against the default rotation policy, and what to do about it.
    pub fn status(&self) -> Result<KeyStatusReport, MmError> {
        let (makes, newest_unavailable) = self.makes();
        let policy = KeyAgePolicy::DEFAULT;
        let now = now_unix_ms();
        let mut keys = Vec::new();
        for kind in ManagedKeyKind::ALL {
            if let Some(key) = self.key(kind)? {
                keys.push(KeyStatus::new(
                    key,
                    self.next_key(kind)?,
                    (makes, policy),
                    now,
                ));
            }
        }
        Ok(KeyStatusReport {
            makes,
            newest_unavailable,
            policy,
            keys,
        })
    }

    /// The vault a staged key's passphrase goes to; none where mm cannot
    /// protect a key.
    fn staged_vault(&self) -> Option<KeyVaultKind> {
        self.dependencies
            .files
            .cannot_protect()
            .is_none()
            .then(|| self.target_vault())
    }

    /// The one way a passphrase leaves the vault: for authenticating with
    /// the key of `kind`, and no other.
    #[must_use]
    pub fn unlock(self: &Arc<Self>, kind: ManagedKeyKind) -> Arc<dyn KeyUnlock> {
        Arc::new(KindUnlock {
            service: Arc::clone(self),
            kind,
        })
    }
}

struct KindUnlock {
    service: Arc<KeyService>,
    kind: ManagedKeyKind,
}

impl KeyUnlock for KindUnlock {
    fn manages(&self, path: &Path) -> bool {
        let own = self.service.path(self.kind);
        path == own || path == crate::domain::key::next_key_path(&own)
    }

    fn passphrase(&self, path: &Path) -> Result<KeyPassphrase, MmError> {
        let kind = self.kind;
        if !self.manages(path) {
            return Err(MmError::Security {
                message: format!("{} is not {}", path.display(), kind.description()),
            });
        }
        let _phase = crate::app::timing::phase("key.unlock");
        let facts = self.service.facts(path)?;
        let home = self.service.home_path(kind, facts.algorithm);
        let entry = KeyEntry {
            kind,
            path: &home,
            fingerprint: &facts.fingerprint,
        };
        let vault = self.service.holding_vault(&entry)?;
        let recovery = format!(
            "If the keychain is locked, unlock it and run the command again. If the entry is gone, the key cannot be recovered: run `mm key rotate{flag}`, then `mm key show{flag}` and have an admin register the new public key",
            flag = kind.flag()
        );
        match vault.fetch(&entry) {
            Ok(Some(passphrase)) => Ok(passphrase),
            Ok(None) => Err(MmError::Secret {
                message: format!(
                    "{} is encrypted and its passphrase is not in {}. {recovery}",
                    kind.description(),
                    vault.kind().description()
                ),
            }),
            Err(error) => Err(MmError::Secret {
                message: format!(
                    "{} is encrypted and {} did not release its passphrase: {error}. {recovery}",
                    kind.description(),
                    vault.kind().description()
                ),
            }),
        }
    }
}

fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}
