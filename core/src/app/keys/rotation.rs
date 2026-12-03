//! Rotating a key: a new key beside the current one until the rotation is
//! finished, or at once for a security key or a key whose passphrase is
//! lost.

use super::KeyOutcome;
use super::KeyService;
use crate::app::ports::KeyEntry;
use crate::domain::error::MmError;
use crate::domain::key::{
    KeyAlgorithm, KeyChange, KeyChangePlan, KeyChangeStep, KeyProtection, ManagedKey,
    ManagedKeyKind, next_key_path,
};

impl KeyService {
    /// What `mm key rotate` would do. A key under a passphrase gets a new
    /// key of the same type beside it, and both are offered until the
    /// rotation is finished, so the device keeps its access while hosts
    /// learn the new key: a sole admin can rotate. A security key is
    /// replaced at once.
    pub fn rotate_plan(&self, kind: ManagedKeyKind) -> Result<KeyChangePlan, MmError> {
        let key = self.existing(kind)?;
        self.no_rotation_in_progress(kind)?;
        let security = key.protection == KeyProtection::SecurityKey;
        let at_once = security || matches!(key.protection, KeyProtection::PassphraseMissing { .. });
        let protected = !security && self.dependencies.files.cannot_protect().is_none();
        Ok(KeyChangePlan::new(vec![KeyChangeStep {
            kind,
            fingerprint: key.fingerprint,
            change: if at_once {
                KeyChange::Replace
            } else {
                KeyChange::Stage
            },
            algorithm: None,
            vault: protected.then(|| self.target_vault()),
            keeps_access: !at_once,
        }]))
    }

    pub(super) fn no_rotation_in_progress(&self, kind: ManagedKeyKind) -> Result<(), MmError> {
        match self.next_key(kind)? {
            Some(next) => Err(MmError::Environment {
                message: format!(
                    "a rotation of {} is in progress: the new key {} waits beside it. Finish it with `mm key upgrade`, or `mm key rotate{} --finish` once every users file lists the new key and was synced",
                    kind.description(),
                    next.fingerprint,
                    kind.flag()
                ),
            }),
            None => Ok(()),
        }
    }

    /// What `mm key rotate --finish` would do: the new key takes the
    /// current one's place.
    pub fn finish_plan(&self, kind: ManagedKeyKind) -> Result<KeyChangePlan, MmError> {
        let next = self.next_key(kind)?.ok_or_else(|| MmError::Environment {
            message: format!(
                "no rotation of {} is in progress; `mm key rotate{}` starts one",
                kind.description(),
                kind.flag()
            ),
        })?;
        Ok(KeyChangePlan::new(vec![KeyChangeStep {
            kind,
            fingerprint: next.fingerprint,
            change: KeyChange::Finish,
            algorithm: None,
            vault: None,
            keeps_access: false,
        }]))
    }

    /// Finishes a rotation: the new key replaces the current one, whose
    /// passphrase is forgotten. Connections made with the old key close.
    pub fn finish(&self, kind: ManagedKeyKind, reviewed: &str) -> Result<KeyOutcome, MmError> {
        let command = format!("mm key rotate{} --finish", kind.flag());
        self.finish_plan(kind)?
            .check(reviewed, &command)
            .map_err(|message| MmError::Security { message })?;
        self.finish_rotation(kind)
    }

    /// Puts the new key where a key of its type goes and drops the old
    /// one. The new key is in place before the old one goes, so a failure
    /// on the way leaves a key that works.
    pub(super) fn finish_rotation(&self, kind: ManagedKeyKind) -> Result<KeyOutcome, MmError> {
        let old = self.existing(kind)?;
        let next = self.next_key(kind)?.ok_or_else(|| MmError::State {
            message: format!("the new key of {} is gone", kind.description()),
        })?;
        let files = &self.dependencies.files;
        let place = self.home_path(kind, next.algorithm);
        self.dependencies.connections.close_all();
        files.replace(&next.path, &place)?;
        if place != old.path {
            for line in files.replaced(&old.path)? {
                files.remember_replaced(&place, &line)?;
            }
            files.forget_replaced(&old.path)?;
            files.delete(&old.path)?;
        }
        self.forget(&KeyEntry {
            kind,
            path: &self.home_path(kind, old.algorithm),
            fingerprint: &old.fingerprint,
        });
        let mut outcome = self.outcome(kind, Vec::new())?;
        outcome.replaced = Some(old.fingerprint);
        Ok(outcome)
    }

    /// Starts a rotation (a key under a passphrase), or replaces a security
    /// key at once.
    pub fn rotate(&self, kind: ManagedKeyKind, reviewed: &str) -> Result<KeyOutcome, MmError> {
        let command = format!("mm key rotate{}", kind.flag());
        let plan = self.rotate_plan(kind)?;
        plan.check(reviewed, &command)
            .map_err(|message| MmError::Security { message })?;
        if plan
            .steps
            .iter()
            .any(|step| step.change == KeyChange::Stage)
        {
            return self.stage(kind, None);
        }
        self.replace_at_once(kind)
    }

    /// Makes the new key beside the current one, of `algorithm` or of the
    /// current key's type. Nothing else changes.
    pub(super) fn stage(
        &self,
        kind: ManagedKeyKind,
        algorithm: Option<KeyAlgorithm>,
    ) -> Result<KeyOutcome, MmError> {
        let old = self.existing(kind)?;
        let next = next_key_path(&old.path);
        let notes = self.generate(
            kind,
            &next,
            (algorithm.unwrap_or(old.algorithm), false),
            old.generation + 1,
        )?;
        self.dependencies.connections.close_all();
        let key = self.next_key(kind)?.ok_or_else(|| MmError::State {
            message: format!("{} is gone", next.display()),
        })?;
        Ok(KeyOutcome {
            key,
            notes,
            replaced: Some(old.fingerprint),
        })
    }

    /// Replaces a security key, or a key whose passphrase is lost, with a
    /// new one of the same type at once.
    fn replace_at_once(&self, kind: ManagedKeyKind) -> Result<KeyOutcome, MmError> {
        let old = self.existing(kind)?;
        let path = old.path.clone();
        let staged = next_key_path(&path);
        let files = &self.dependencies.files;
        files.delete(&staged)?;
        let notes = self.generate(
            kind,
            &staged,
            (old.algorithm, old.protection == KeyProtection::SecurityKey),
            old.generation + 1,
        )?;
        let new = self.facts(&staged)?;
        self.dependencies.connections.close_all();
        if let Err(error) = files.replace(&staged, &path) {
            self.forget(&KeyEntry {
                kind,
                path: &path,
                fingerprint: &new.fingerprint,
            });
            if let Err(cleanup) = files.delete(&staged) {
                tracing::warn!(%cleanup, "could not remove a new key that did not replace the old one");
            }
            return Err(error);
        }
        self.forget(&KeyEntry {
            kind,
            path: &path,
            fingerprint: &old.fingerprint,
        });
        let mut outcome = self.outcome(kind, notes)?;
        if kind == ManagedKeyKind::Agent
            && let Err(error) = files.remember_replaced(&path, &old.public_key)
        {
            outcome.notes.push(format!(
                "mm could not record the old public key ({error}), so `mm team join --agent` will add the new key beside it: remove the line of {} from your entry in the users file by hand",
                old.fingerprint
            ));
        }
        outcome.replaced = Some(old.fingerprint);
        Ok(outcome)
    }

    /// The public keys of this device that rotations replaced since the
    /// users file last took this device's key: the lines `mm team join`
    /// may take out of the user's entry, and no others.
    pub fn replaced(&self, kind: ManagedKeyKind) -> Result<Vec<String>, MmError> {
        self.dependencies.files.replaced(&self.path(kind))
    }

    /// Forgets them, once the users file has the new key in their place.
    pub fn forget_replaced(&self, kind: ManagedKeyKind) -> Result<(), MmError> {
        self.dependencies.files.forget_replaced(&self.path(kind))
    }

    /// What `mm team join` puts in the user's entry, and the fingerprints
    /// it takes out: while a rotation is in progress the new key goes in
    /// and the current one comes out; the keys earlier rotations replaced
    /// come out too. Never another device's key.
    pub fn joining(&self, kind: ManagedKeyKind) -> Result<(ManagedKey, Vec<String>), MmError> {
        let current = self.existing(kind)?;
        let mut leaving = self
            .replaced(kind)?
            .iter()
            .filter_map(|line| {
                crate::domain::host_policy::parse_public_key(line)
                    .ok()
                    .map(|key| key.fingerprint)
            })
            .collect::<Vec<_>>();
        match self.next_key(kind)? {
            Some(next) => {
                leaving.push(current.fingerprint);
                Ok((next, leaving))
            }
            None => Ok((current, leaving)),
        }
    }
}
