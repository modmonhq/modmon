//! Pulling a rollout's images across nodes before their stacks are replaced:
//! all at once (`RolloutStep::Pull`) when no planned stack depends on another
//! via `after:`, or one `after:` layer at a time (`RolloutStep::PullStacks`).

use super::*;

/// The stacks of `layer` that run on `node`, in `layer`'s order.
fn stacks_for_node(rollout: &ClusterRollout, layer: &[usize], node: &str) -> Vec<String> {
    let mut stacks = Vec::new();
    for &index in layer {
        let Some(stage) = rollout.stages.get(index) else {
            continue;
        };
        if stage.batches.iter().flatten().any(|name| name == node)
            && !stacks.iter().any(|existing| existing == &stage.stack)
        {
            stacks.push(stage.stack.clone());
        }
    }
    stacks
}

/// Names of the stacks in `layer`, joined for timing and progress labels.
fn layer_names(rollout: &ClusterRollout, layer: &[usize]) -> String {
    layer
        .iter()
        .filter_map(|index| rollout.stages.get(*index))
        .map(|stage| stage.stack.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

impl RemoteEnvironment {
    /// Pulls whatever images the rollout pulls before any node is replaced:
    /// every stack when `pull_first` is set, or layer 0 when `pull_layers`
    /// separates stacks by `after:`. No container changes; on failure the
    /// lock is given up everywhere.
    pub(super) async fn pull_before_rollout(
        &self,
        plan_hash: &str,
        nodes: &[&RemoteNode],
        rollout: &ClusterRollout,
        progress: NodeProgress<'_>,
    ) -> Result<(), MmError> {
        if rollout.pull_first {
            self.pull_all(plan_hash, nodes, rollout, progress).await
        } else if let Some(first_layer) = rollout.pull_layers.first() {
            self.pull_first_layer(plan_hash, nodes, rollout, first_layer, progress)
                .await
        } else {
            Ok(())
        }
    }

    /// Has every node of the plan pull the images it runs. No container
    /// changes; when a node fails, the lock is given up everywhere and
    /// nothing else was done.
    async fn pull_all(
        &self,
        plan_hash: &str,
        nodes: &[&RemoteNode],
        rollout: &ClusterRollout,
        progress: NodeProgress<'_>,
    ) -> Result<(), MmError> {
        let _phase = crate::app::timing::phase("rollout.pull");
        let patience = rollout.pull_timeout().saturating_add(SETUP_PATIENCE);
        let pulled = join_all(nodes.iter().map(|node| {
            self.with_heartbeat(
                Watched {
                    node,
                    step: "pulling images",
                    operation: plan_hash,
                },
                progress,
                step(node, plan_hash, RolloutStep::Pull, patience),
            )
        }))
        .await;
        let refused = nodes
            .iter()
            .zip(pulled)
            .find_map(|(node, pulled)| pulled.err().map(|error| (node, error)));
        let Some((node, error)) = refused else {
            return Ok(());
        };
        join_all(
            nodes
                .iter()
                .map(|node| step(node, plan_hash, RolloutStep::Release, LOCK_PATIENCE)),
        )
        .await;
        Err(in_node(node.name.as_deref(), error))
    }

    /// Has every node that runs a stack in layer 0 pull those stacks' images
    /// before any node begins. On failure, releases every node's lock.
    async fn pull_first_layer(
        &self,
        plan_hash: &str,
        nodes: &[&RemoteNode],
        rollout: &ClusterRollout,
        layer: &[usize],
        progress: NodeProgress<'_>,
    ) -> Result<(), MmError> {
        let targets = nodes
            .iter()
            .filter_map(|node| {
                let stacks = stacks_for_node(rollout, layer, self.name_of(node));
                (!stacks.is_empty()).then_some((*node, stacks))
            })
            .collect::<Vec<_>>();
        if targets.is_empty() {
            return Ok(());
        }
        let names = layer_names(rollout, layer);
        let _phase = crate::app::timing::phase_of("rollout.pull", &names);
        let patience = rollout.pull_timeout().saturating_add(SETUP_PATIENCE);
        let pulled = join_all(targets.iter().map(|(node, stacks)| {
            let label = format!("pulling images ({})", stacks.join(", "));
            let request = RolloutStep::PullStacks {
                stacks: stacks.clone(),
            };
            async move {
                self.with_heartbeat(
                    Watched {
                        node,
                        step: &label,
                        operation: plan_hash,
                    },
                    progress,
                    step(node, plan_hash, request, patience),
                )
                .await
            }
        }))
        .await;
        let refused = targets
            .iter()
            .zip(pulled)
            .find_map(|((node, _), pulled)| pulled.err().map(|error| (*node, error)));
        let Some((node, error)) = refused else {
            return Ok(());
        };
        join_all(
            nodes
                .iter()
                .map(|node| step(node, plan_hash, RolloutStep::Release, LOCK_PATIENCE)),
        )
        .await;
        Err(in_node(node.name.as_deref(), error))
    }
}

impl Walk<'_> {
    /// Pulls the images for `layer` across every node that runs a stack in it,
    /// after earlier `after:` layers are healthy. Returns a fault to unwind
    /// the rollout when any node fails to pull.
    pub(super) async fn pull_layer(&self, layer: &[usize]) -> Option<Fault> {
        let targets = (0..self.nodes.len())
            .filter_map(|index| {
                let stacks = stacks_for_node(self.rollout, layer, self.name(index));
                (!stacks.is_empty()).then_some((index, stacks))
            })
            .collect::<Vec<_>>();
        if targets.is_empty() {
            return None;
        }
        let names = layer_names(self.rollout, layer);
        let _phase = crate::app::timing::phase_of("rollout.pull", &names);
        let patience = self.rollout.pull_timeout().saturating_add(SETUP_PATIENCE);
        let pulled = join_all(targets.iter().map(|(index, stacks)| {
            self.step(
                *index,
                RolloutStep::PullStacks {
                    stacks: stacks.clone(),
                },
                patience,
            )
        }))
        .await;
        targets
            .into_iter()
            .zip(pulled)
            .find_map(|((index, stacks), pulled)| {
                let error = pulled.err()?;
                let text = if matches!(error, MmError::Timeout { .. }) {
                    error.to_string()
                } else {
                    format!("while pulling images for {}: {error}", stacks.join(", "))
                };
                Some(Fault {
                    index,
                    stack: (stacks.len() == 1).then(|| stacks[0].clone()),
                    service: None,
                    text,
                    log: Vec::new(),
                    undone: false,
                    preparing: !self.begun.contains(&index),
                    code: Some(error.code().to_owned()),
                })
            })
    }
}
