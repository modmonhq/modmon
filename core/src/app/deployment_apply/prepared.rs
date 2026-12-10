//! The environment a rollout's steps share on a node: reviewed, compiled
//! and logged in once, at the first step that needs it, and forgotten when
//! the rollout finishes or rolls back. Each step still publishes and
//! disposes of its own files.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use super::*;
use crate::app::ports::TargetOperationLockGuard;
use crate::domain::environment::CompiledEnvironmentBundle;
use crate::domain::runtime::RegistryCredential;
use crate::domain::target::TargetId;

/// How long a rollout's environment is kept after its last step.
const IDLE: Duration = Duration::from_secs(10 * 60);
/// How many rollouts' environments a node keeps at once.
const KEPT: usize = 4;

/// What every step of one operation deploys with.
pub struct EnvironmentMaterial {
    pub compiled: Option<CompiledEnvironmentBundle>,
    pub registry_credentials: Vec<RegistryCredential>,
}

type Entry = (OperationId, Instant, Arc<EnvironmentMaterial>);

/// The environments of the rollouts in progress on a node, and the shared
/// target-lock handles that allow concurrent stack steps of the same rollout
/// to run side by side without contending on the OS target lock.
#[derive(Default)]
pub struct PreparedEnvironments {
    entries: Mutex<Vec<Entry>>,
    rollout_locks: Mutex<HashMap<(TargetId, String), Weak<dyn TargetOperationLockGuard>>>,
    compile_locks: Mutex<HashMap<OperationId, Weak<tokio::sync::Mutex<()>>>>,
}

impl std::fmt::Debug for PreparedEnvironments {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PreparedEnvironments")
            .field("kept", &self.len())
            .finish()
    }
}

impl PreparedEnvironments {
    /// How many operations have an environment kept.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.lock().map_or(0, |entries| entries.len())
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether `operation` has an environment kept.
    #[must_use]
    pub fn holds(&self, operation: OperationId) -> bool {
        self.entries.lock().is_ok_and(|entries| {
            entries
                .iter()
                .any(|(kept, used, _)| *kept == operation && used.elapsed() < IDLE)
        })
    }

    pub fn get(&self, operation: OperationId) -> Option<Arc<EnvironmentMaterial>> {
        let Ok(mut entries) = self.entries.lock() else {
            return None;
        };
        entries.retain(|(_, used, _)| used.elapsed() < IDLE);
        let index = entries.iter().position(|(kept, _, _)| *kept == operation)?;
        let (_, _, material) = entries.remove(index);
        entries.push((operation, Instant::now(), Arc::clone(&material)));
        Some(material)
    }

    pub fn keep(&self, operation: OperationId, material: Arc<EnvironmentMaterial>) {
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        entries.retain(|(kept, used, _)| *kept != operation && used.elapsed() < IDLE);
        if entries.len() >= KEPT {
            entries.remove(0);
        }
        entries.push((operation, Instant::now(), material));
    }

    /// Drops the environment of `operation`, when one is kept.
    pub fn forget(&self, operation: OperationId) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.retain(|(kept, _, _)| *kept != operation);
        }
    }

    /// Reuses an active target-lock guard held by another concurrent step of
    /// the same `(target_id, plan_hash)` rollout, or acquires a fresh OS lock
    /// when none is currently held.
    pub fn acquire_rollout_lock(
        &self,
        target_id: TargetId,
        plan_hash: &str,
        acquire: impl FnOnce() -> Result<Box<dyn TargetOperationLockGuard>, MmError>,
    ) -> Result<Arc<dyn TargetOperationLockGuard>, MmError> {
        let key = (target_id, plan_hash.to_owned());
        let mut locks = self
            .rollout_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        locks.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = locks.get(&key).and_then(Weak::upgrade) {
            return Ok(existing);
        }
        let guard: Arc<dyn TargetOperationLockGuard> = Arc::from(acquire()?);
        locks.insert(key, Arc::downgrade(&guard));
        Ok(guard)
    }

    /// Serializes concurrent environment compilation for the same `operation_id`
    /// so simultaneous rollout steps coalesce onto one review/compile pass.
    pub(super) fn acquire_compile_lock(
        &self,
        operation_id: OperationId,
    ) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .compile_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        locks.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = locks.get(&operation_id).and_then(Weak::upgrade) {
            return existing;
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(operation_id, Arc::downgrade(&lock));
        lock
    }
}

impl DeploymentService {
    /// The rollout's steps on a cluster node share one prepared
    /// environment (see [`PreparedEnvironments`]).
    #[must_use]
    pub fn with_prepared_environments(mut self, prepared: Arc<PreparedEnvironments>) -> Self {
        self.prepared = Some(prepared);
        self
    }

    /// The reviewed, compiled environment of `plan` and its registry
    /// logins: the one this operation kept before, or a new one, kept
    /// with `keep`.
    pub(super) async fn environment_material(
        &self,
        selection: &WorkspaceSelection,
        plan: &DeploymentPlan,
        operation_id: OperationId,
        keep: bool,
    ) -> Result<Arc<EnvironmentMaterial>, MmError> {
        if let Some(material) = self
            .prepared
            .as_ref()
            .and_then(|prepared| prepared.get(operation_id))
        {
            return Ok(material);
        }
        let _compile_guard = match (&self.prepared, keep) {
            (Some(prepared), true) => {
                let lock = prepared.acquire_compile_lock(operation_id);
                let guard = lock.lock_owned().await;
                if let Some(material) = prepared.get(operation_id) {
                    return Ok(material);
                }
                Some(guard)
            }
            _ => None,
        };
        let selection = &selection.with_release(plan.release.clone());
        let review = self.ports.environments.review(selection).await?;
        if review.digest() != plan.environment_review.digest() {
            return Err(MmError::State {
                message: "environment metadata changed after the reviewed deployment plan"
                    .to_owned(),
            });
        }
        let compiled = if review.services.is_empty() {
            None
        } else {
            Some(self.ports.environments.compile(selection).await?)
        };
        let registry_credentials = self
            .ports
            .environments
            .registry_credentials(selection)
            .await?;
        if !registry_credentials.is_empty() && compiled.is_none() {
            return Err(MmError::Environment {
                message: "registries: needs at least one service with a compiled environment to carry its logins".to_owned(),
            });
        }
        let material = Arc::new(EnvironmentMaterial {
            compiled,
            registry_credentials,
        });
        if let (Some(prepared), true) = (&self.prepared, keep) {
            prepared.keep(operation_id, Arc::clone(&material));
        }
        Ok(material)
    }

    /// Forgets the environment of an operation that ended.
    pub(super) fn forget_environment(&self, operation_id: OperationId) {
        if let Some(prepared) = &self.prepared {
            prepared.forget(operation_id);
        }
    }
}
