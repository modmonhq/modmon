//! `mm key upgrade`: the review and the apply that bring this device's
//! keys to the newest type every host of the project takes, for the CLI
//! and the MCP server alike.

use std::sync::Arc;

use super::{KeyOutcome, KeyService};
use crate::app::ports::KeyReachSource;
use crate::domain::error::MmError;
use crate::domain::key::{KeyChange, KeyUpgradeInputs, KeyUpgradePlan, plan_upgrade};

pub const UPGRADE_COMMAND: &str = "mm key upgrade";

/// The keys an applied upgrade changed, and what to run next.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct KeyUpgradeOutcome {
    pub keys: Vec<KeyOutcome>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub next: Vec<String>,
}

pub struct KeyUpgradeService {
    keys: Arc<KeyService>,
    reach: Arc<dyn KeyReachSource>,
}

impl KeyUpgradeService {
    #[must_use]
    pub fn new(keys: Arc<KeyService>, reach: Arc<dyn KeyReachSource>) -> Self {
        Self { keys, reach }
    }

    /// The review: every key of this device, the hosts of the project, and
    /// what applying it changes. Changes nothing.
    pub async fn plan(&self) -> Result<KeyUpgradePlan, MmError> {
        let status = self.keys.status()?;
        let reach = self.reach.reach().await;
        Ok(plan_upgrade(&KeyUpgradeInputs {
            keys: &status.keys,
            local_gap: self.keys.makes().1,
            reach: &reach,
            vault: self.keys.staged_vault(),
        }))
    }

    /// Applies a reviewed plan. Made again first, so a key or host that
    /// changed since the review refuses the hash.
    pub async fn apply(&self, reviewed: &str) -> Result<KeyUpgradeOutcome, MmError> {
        let plan = self.plan().await?;
        plan.change
            .check(reviewed, UPGRADE_COMMAND)
            .map_err(|message| MmError::Security { message })?;
        let mut keys = Vec::new();
        for step in &plan.change.steps {
            match step.change {
                KeyChange::Stage => keys.push(self.keys.stage(step.kind, step.algorithm)?),
                KeyChange::Finish => keys.push(self.keys.finish_rotation(step.kind)?),
                KeyChange::Encrypt
                | KeyChange::MoveToKeychain
                | KeyChange::Replace
                | KeyChange::Remove => {}
            }
        }
        Ok(KeyUpgradeOutcome {
            keys,
            next: plan.next,
        })
    }
}
