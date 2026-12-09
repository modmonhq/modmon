//! A rollout's images pulled on a node before any node is replaced.

use futures_util::StreamExt as _;

use super::*;

/// How many stacks a node pulls the images of at once.
const STACKS_AT_ONCE: usize = 2;

impl DeploymentService {
    /// Pulls the images of `stacks` (or every stack when `None`) of `plan`,
    /// this node's reviewed part of a rollout, that the node lacks, each stack
    /// within the plan's `deploy.pull-timeout`. No container changes.
    pub async fn pull_planned(
        &self,
        selection: &WorkspaceSelection,
        plan: &DeploymentPlan,
        stacks: Option<&[String]>,
    ) -> Result<(), MmError> {
        let (_, _, target) = self.selected_target(selection)?;
        validate_target(plan, &target)?;
        let selected = match stacks {
            None => plan.stacks.iter().collect::<Vec<_>>(),
            Some(requested) => {
                let mut found = Vec::with_capacity(requested.len());
                for name in requested {
                    let stack = plan
                        .stacks
                        .iter()
                        .find(|stack| stack.stack == *name)
                        .ok_or_else(|| MmError::State {
                            message: format!(
                                "plan {} has no stack '{name}' on this host",
                                plan.plan_hash
                            ),
                        })?;
                    if !found
                        .iter()
                        .any(|existing: &&DeploymentStackPlan| existing.stack == stack.stack)
                    {
                        found.push(stack);
                    }
                }
                found
            }
        };
        if selected.is_empty() {
            return Ok(());
        }
        let running = self.running_rollout(selection, &plan.plan_hash)?;
        let mut environment = match &running {
            Some(running) => {
                self.prepare_rollout_environment(selection, &running.plan, running.operation_id)
                    .await?
            }
            None => {
                self.prepare_environment(selection, plan, OperationId::new())
                    .await?
            }
        };
        let targets = selected
            .into_iter()
            .map(|stack| stack_runtime_target(plan, &target, stack, environment.bundle(), false))
            .collect::<Vec<_>>();
        let mut pulling = Vec::with_capacity(targets.len());
        for runtime_target in &targets {
            pulling.push(self.pull_images(plan, runtime_target, None));
        }
        let pulled = futures_util::stream::iter(pulling)
            .buffered(STACKS_AT_ONCE)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<()>, MmError>>();
        environment.dispose()?;
        pulled.map(drop)
    }
}
