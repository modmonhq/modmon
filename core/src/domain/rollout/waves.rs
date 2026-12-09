//! Stacks that roll out side by side.
//!
//! The stages of a cluster rollout go in waves, one or more per layer of the
//! stacks' `after:` order. A stage may share a wave with other stages of its
//! layer when it has no jobs, no `ahead` services, and no service that pauses
//! on failure: single-batch stages share a wave together, and multi-batch
//! stages share a wave when they roll through the exact same node batches.
//! Any other stage is a wave of its own, in the stages' order.

use std::collections::{BTreeMap, BTreeSet};

use super::RolloutStage;

/// How many stacks a node rolls out at once in a shared wave.
pub const STACKS_AT_ONCE: usize = 4;

/// Whether `stage` may roll out side by side with others.
#[must_use]
pub fn shares_a_wave(stage: &RolloutStage) -> bool {
    stage.jobs.is_empty()
        && stage.ahead.is_empty()
        && stage.pause_on_failure.is_empty()
        && !stage.batches.is_empty()
}

/// Whether two stages may share the same wave: both are eligible, and either
/// both have one batch of nodes or both roll through the exact same batches.
#[must_use]
pub fn share_same_wave(left: &RolloutStage, right: &RolloutStage) -> bool {
    shares_a_wave(left)
        && shares_a_wave(right)
        && ((left.batches.len() == 1 && right.batches.len() == 1) || left.batches == right.batches)
}

/// All stacks each stack transitively follows in `after`, guarding against
/// cycles with a visited set so omitted intermediate stacks still preserve
/// dependency order.
fn transitive_after(
    after: &BTreeMap<String, BTreeSet<String>>,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut closure = BTreeMap::new();
    for stack in after.keys() {
        let mut seen = BTreeSet::new();
        let mut pending = after
            .get(stack)
            .into_iter()
            .flatten()
            .cloned()
            .collect::<Vec<_>>();
        while let Some(dependency) = pending.pop() {
            if seen.insert(dependency.clone())
                && let Some(next) = after.get(&dependency)
            {
                pending.extend(next.iter().cloned());
            }
        }
        closure.insert(stack.clone(), seen);
    }
    closure
}

/// The layer of each stage: 0 for a stage that follows none of the others
/// (directly or transitively), else one more than the deepest stage it
/// follows. `after` maps a stack to the stacks it follows.
fn layers(stages: &[RolloutStage], after: &BTreeMap<String, BTreeSet<String>>) -> Vec<usize> {
    let reachable = transitive_after(after);
    let mut layers = vec![0; stages.len()];
    for (index, stage) in stages.iter().enumerate() {
        let follows = reachable.get(&stage.stack);
        let layer = stages[..index]
            .iter()
            .enumerate()
            .filter(|(_, earlier)| follows.is_some_and(|follows| follows.contains(&earlier.stack)))
            .map(|(earlier, _)| layers[earlier] + 1)
            .max()
            .unwrap_or(0);
        layers[index] = layer;
    }
    layers
}

/// The waves of `stages`, as indices into them. Empty when no two stages
/// roll out side by side.
#[must_use]
pub fn waves_of(
    stages: &[RolloutStage],
    after: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<Vec<usize>> {
    waves_of_with(stages, after, true)
}

/// Like [`waves_of`], restricting shared waves to single-batch stages when
/// `batched_waves` is `false` (for daemons that only accept single-batch
/// shared waves).
#[must_use]
pub fn waves_of_with(
    stages: &[RolloutStage],
    after: &BTreeMap<String, BTreeSet<String>>,
    batched_waves: bool,
) -> Vec<Vec<usize>> {
    let layers = layers(stages, after);
    let mut order = (0..stages.len()).collect::<Vec<_>>();
    order.sort_by_key(|index| (layers[*index], *index));
    let mut waves = Vec::<Vec<usize>>::new();
    let mut position = 0;
    while position < order.len() {
        let layer = layers[order[position]];
        let end = order[position..]
            .iter()
            .position(|index| layers[*index] != layer)
            .map_or(order.len(), |offset| position + offset);
        let mut layer_waves = Vec::<Vec<usize>>::new();
        for &index in &order[position..end] {
            let stage = &stages[index];
            let can_join = shares_a_wave(stage) && (batched_waves || stage.batches.len() == 1);
            if can_join
                && let Some(group) = layer_waves.iter_mut().find(|wave| {
                    wave.first()
                        .is_some_and(|first| share_same_wave(&stages[*first], stage))
                })
            {
                group.push(index);
            } else {
                layer_waves.push(vec![index]);
            }
        }
        waves.extend(layer_waves);
        position = end;
    }
    if waves.iter().all(|wave| wave.len() < 2) {
        return Vec::new();
    }
    waves
}

/// Checks `waves` against `stages` and this node's `after:` order: every
/// stage once, a shared wave of stages that may share one, and every stage
/// after the stages it follows.
pub fn check_waves(
    waves: &[Vec<usize>],
    stages: &[RolloutStage],
    after: &BTreeMap<String, BTreeSet<String>>,
) -> Result<(), String> {
    if waves.is_empty() {
        return Ok(());
    }
    let mut wave_of = vec![None; stages.len()];
    for (number, wave) in waves.iter().enumerate() {
        let mut first_stage: Option<&RolloutStage> = None;
        for index in wave {
            let slot = wave_of
                .get_mut(*index)
                .ok_or("the cluster plan's waves name a stage it does not have")?;
            if slot.replace(number).is_some() {
                return Err("the cluster plan's waves name a stage twice".to_owned());
            }
            if wave.len() > 1 {
                let stage = &stages[*index];
                if !shares_a_wave(stage) {
                    return Err(format!(
                        "the cluster plan rolls stack '{}' out beside others, which its jobs or settings do not allow",
                        stage.stack
                    ));
                }
                if let Some(first) = first_stage {
                    if !share_same_wave(first, stage) {
                        return Err(format!(
                            "the cluster plan rolls stack '{}' out beside '{}', which has different node batches",
                            stage.stack, first.stack
                        ));
                    }
                } else {
                    first_stage = Some(stage);
                }
            }
        }
    }
    let reachable = transitive_after(after);
    for (index, stage) in stages.iter().enumerate() {
        let Some(wave) = wave_of[index] else {
            return Err(format!(
                "the cluster plan's waves leave out stack '{}'",
                stage.stack
            ));
        };
        for earlier in reachable.get(&stage.stack).into_iter().flatten() {
            let before = stages
                .iter()
                .position(|other| &other.stack == earlier)
                .and_then(|position| wave_of[position]);
            if before.is_some_and(|before| before >= wave) {
                return Err(format!(
                    "the cluster plan rolls stack '{}' out before or beside '{earlier}', which `after:` puts first",
                    stage.stack
                ));
            }
        }
    }
    Ok(())
}

/// The stages grouped by `after:` dependency layer, as indices into `stages`.
/// Empty when every stage is in layer 0 (no planned stage follows another via
/// `after:`).
#[must_use]
pub fn pull_layers_of(
    stages: &[RolloutStage],
    after: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<Vec<usize>> {
    let stage_layers = layers(stages, after);
    let max_layer = stage_layers.iter().copied().max().unwrap_or(0);
    if max_layer == 0 {
        return Vec::new();
    }
    let mut grouped = vec![Vec::new(); max_layer + 1];
    for (index, layer) in stage_layers.into_iter().enumerate() {
        grouped[layer].push(index);
    }
    grouped
}

/// Checks `pull_layers` against `pull_first`, `stages`, and this node's
/// `after:` order: empty when unused, otherwise mutually exclusive with
/// `pull_first`, at least two non-empty layers, every stage once, and every
/// stage after the stages its `after:` puts first.
pub fn check_pull_layers(
    pull_layers: &[Vec<usize>],
    pull_first: bool,
    stages: &[RolloutStage],
    after: &BTreeMap<String, BTreeSet<String>>,
) -> Result<(), String> {
    if pull_layers.is_empty() {
        return Ok(());
    }
    if pull_first {
        return Err(
            "the cluster plan sets both global pre-pull and per-layer image pulls".to_owned(),
        );
    }
    if pull_layers.len() < 2 {
        return Err("the cluster plan's pull layers have fewer than two layers".to_owned());
    }
    let mut layer_of = vec![None; stages.len()];
    for (number, layer) in pull_layers.iter().enumerate() {
        if layer.is_empty() {
            return Err("the cluster plan has an empty pull layer".to_owned());
        }
        for index in layer {
            let slot = layer_of
                .get_mut(*index)
                .ok_or("the cluster plan's pull layers name a stage it does not have")?;
            if slot.replace(number).is_some() {
                return Err("the cluster plan's pull layers name a stage twice".to_owned());
            }
        }
    }
    let reachable = transitive_after(after);
    for (index, stage) in stages.iter().enumerate() {
        let Some(layer) = layer_of[index] else {
            return Err(format!(
                "the cluster plan's pull layers leave out stack '{}'",
                stage.stack
            ));
        };
        for earlier in reachable.get(&stage.stack).into_iter().flatten() {
            let before = stages
                .iter()
                .position(|other| &other.stack == earlier)
                .and_then(|position| layer_of[position]);
            if before.is_some_and(|before| before >= layer) {
                return Err(format!(
                    "the cluster plan pulls stack '{}' before or beside '{earlier}', which `after:` puts first",
                    stage.stack
                ));
            }
        }
    }
    Ok(())
}
