//! Topological waves of independent build units executed concurrently.

use std::collections::{BTreeMap, BTreeSet};

use futures_util::StreamExt as _;

use super::*;

/// Maximum number of independent build units built concurrently in one wave.
pub(super) const BUILD_UNITS_AT_ONCE: usize = 4;

struct WaveContext<'a> {
    operation_id: OperationId,
    project_root: &'a std::path::Path,
    plan: &'a ImageBuildPlan,
    earlier: Option<&'a ImageBuildResult>,
    slot_offsets: &'a [usize],
}

struct ResolvedUnit {
    unit_index: usize,
    secrets: BTreeMap<String, SecretMaterial>,
    secret_revisions: BTreeMap<String, String>,
}

struct PreparedVariant {
    slot_index: usize,
    resolved_index: usize,
    unit_index: usize,
    variant_index: usize,
    prepared: PreparedDependentBuild,
    fingerprint: String,
    can_intra_reuse: bool,
    reuse_previous: Option<BuiltImage>,
}

struct DeferredReuse {
    slot_index: usize,
    resolved_index: usize,
    unit_index: usize,
    variant_index: usize,
    fingerprint: String,
    dependencies: Vec<ResolvedBuildDependency>,
}

struct CompletedVariant {
    slot_index: usize,
    fingerprint: String,
    can_intra_reuse: bool,
    image: BuiltImage,
    dependencies: Vec<ResolvedBuildDependency>,
}

struct SlotOutput {
    image: BuiltImage,
    dependencies: Vec<ResolvedBuildDependency>,
}

/// Groups `units` into topological waves by `unit.dependencies`, preserving
/// relative plan order inside every wave.
pub(super) fn build_waves(units: &[ImageBuildUnitPlan]) -> Result<Vec<Vec<usize>>, MmError> {
    let mut depths = BTreeMap::<&str, usize>::new();
    let mut waves = Vec::<Vec<usize>>::new();
    for (index, unit) in units.iter().enumerate() {
        let mut depth = 0_usize;
        for dependency in &unit.dependencies {
            let producer_depth = depths
                .get(dependency.producer_module.as_str())
                .copied()
                .ok_or_else(|| MmError::Build {
                    message: format!(
                        "dependency '{}' was not built before its dependents",
                        dependency.producer_module
                    ),
                })?;
            depth = depth.max(producer_depth + 1);
        }
        depths.insert(unit.module.as_str(), depth);
        if waves.len() <= depth {
            waves.resize_with(depth + 1, Vec::new);
        }
        waves[depth].push(index);
    }
    Ok(waves)
}

impl BuildService {
    pub(super) async fn execute_waves(
        &self,
        operation_id: OperationId,
        project_root: &std::path::Path,
        config: &MmConfig,
        plan: &ImageBuildPlan,
        earlier: Option<&ImageBuildResult>,
    ) -> Result<(Vec<BuiltImage>, Vec<ResolvedBuildDependency>), MmError> {
        let waves = build_waves(&plan.units)?;
        let (slot_offsets, total_variants) = variant_slot_offsets(&plan.units);
        let context = WaveContext {
            operation_id,
            project_root,
            plan,
            earlier,
            slot_offsets: &slot_offsets,
        };
        let mut built = BuiltSoFar::default();
        let mut slots: Vec<Option<SlotOutput>> = (0..total_variants).map(|_| None).collect();

        for wave in waves {
            self.execute_wave(&context, config, &wave, &mut built, &mut slots)
                .await?;
        }

        collect_ordered_outputs(slots)
    }

    async fn execute_wave(
        &self,
        context: &WaveContext<'_>,
        config: &MmConfig,
        wave: &[usize],
        built: &mut BuiltSoFar,
        slots: &mut [Option<SlotOutput>],
    ) -> Result<(), MmError> {
        let mut resolved = Vec::with_capacity(wave.len());
        for &unit_index in wave {
            let unit = &context.plan.units[unit_index];
            let secrets = self
                .resolve_unit_secrets(unit, config, &context.plan.environment)
                .await?;
            let secret_revisions = self
                .secret_revisions_for_reuse(unit, config, &context.plan.environment)
                .await?;
            resolved.push(ResolvedUnit {
                unit_index,
                secrets,
                secret_revisions,
            });
        }

        let (primary, deferred) =
            prepare_wave_variants(context.plan, &resolved, context.slot_offsets, built)?;

        let mut primary_futures = Vec::with_capacity(primary.len());
        for task in &primary {
            primary_futures.push(self.run_primary_variant(
                context,
                &resolved[task.resolved_index],
                task,
            ));
        }
        let primary_outcomes = futures_util::stream::iter(primary_futures)
            .buffered(BUILD_UNITS_AT_ONCE)
            .collect::<Vec<_>>()
            .await;
        for outcome in primary_outcomes {
            record_completed(outcome?, built, slots)?;
        }

        if !deferred.is_empty() {
            let mut deferred_futures = Vec::with_capacity(deferred.len());
            for task in &deferred {
                let previous = built
                    .by_fingerprint
                    .get(&task.fingerprint)
                    .and_then(|index| built.images.get(*index))
                    .ok_or_else(|| MmError::Build {
                        message: format!(
                            "missing in-execution reusable image for module '{}'",
                            context.plan.units[task.unit_index].module
                        ),
                    })?;
                deferred_futures.push(self.run_deferred_reuse(
                    context.plan,
                    &resolved[task.resolved_index],
                    task,
                    previous,
                ));
            }
            let deferred_outcomes = futures_util::stream::iter(deferred_futures)
                .buffered(BUILD_UNITS_AT_ONCE)
                .collect::<Vec<_>>()
                .await;
            for outcome in deferred_outcomes {
                record_completed(outcome?, built, slots)?;
            }
        }
        Ok(())
    }

    async fn run_primary_variant(
        &self,
        context: &WaveContext<'_>,
        resolved: &ResolvedUnit,
        task: &PreparedVariant,
    ) -> Result<CompletedVariant, MmError> {
        let unit = &context.plan.units[task.unit_index];
        let variant = &unit.variants[task.variant_index];
        let mut image = if let Some(previous) = &task.reuse_previous {
            self.reuse_current_execution(
                previous,
                unit,
                variant,
                &task.fingerprint,
                context.plan.publish,
            )
            .await?
        } else if let Some(reused) = self
            .try_reuse(
                context.operation_id,
                context.plan,
                unit,
                variant,
                &task.fingerprint,
            )
            .await?
        {
            reused
        } else if let Some(reused) = self
            .reuse_local(
                context.plan,
                unit,
                variant,
                &task.fingerprint,
                context.earlier,
            )
            .await?
        {
            reused
        } else {
            let run = VariantRun {
                operation_id: context.operation_id,
                project_root: context.project_root,
                plan: context.plan,
                unit,
                variant,
                secrets: &resolved.secrets,
            };
            self.build_new(&run, &task.prepared, &task.fingerprint)
                .await?
        };
        resolved
            .secret_revisions
            .clone_into(&mut image.secret_revisions);
        Ok(CompletedVariant {
            slot_index: task.slot_index,
            fingerprint: task.fingerprint.clone(),
            can_intra_reuse: task.can_intra_reuse,
            image,
            dependencies: task.prepared.dependencies.clone(),
        })
    }

    async fn run_deferred_reuse(
        &self,
        plan: &ImageBuildPlan,
        resolved: &ResolvedUnit,
        task: &DeferredReuse,
        previous: &BuiltImage,
    ) -> Result<CompletedVariant, MmError> {
        let unit = &plan.units[task.unit_index];
        let variant = &unit.variants[task.variant_index];
        let mut image = self
            .reuse_current_execution(previous, unit, variant, &task.fingerprint, plan.publish)
            .await?;
        resolved
            .secret_revisions
            .clone_into(&mut image.secret_revisions);
        Ok(CompletedVariant {
            slot_index: task.slot_index,
            fingerprint: task.fingerprint.clone(),
            can_intra_reuse: true,
            image,
            dependencies: task.dependencies.clone(),
        })
    }
}

fn prepare_wave_variants(
    plan: &ImageBuildPlan,
    resolved: &[ResolvedUnit],
    slot_offsets: &[usize],
    built: &BuiltSoFar,
) -> Result<(Vec<PreparedVariant>, Vec<DeferredReuse>), MmError> {
    let mut primary = Vec::new();
    let mut deferred = Vec::new();
    let mut wave_leaders = BTreeSet::new();
    for (resolved_index, item) in resolved.iter().enumerate() {
        let unit = &plan.units[item.unit_index];
        let can_intra_reuse =
            unit.reuse_policy != BuildReusePolicy::Forbidden && plan.engine.is_none();
        for (variant_index, variant) in unit.variants.iter().enumerate() {
            let slot_index = slot_offsets[item.unit_index] + variant_index;
            let prepared = inject_upstream_digests(plan, unit, variant, &built.images)?;
            let fingerprint = unit_execution_fingerprint(
                &unit.input_fingerprint,
                &plan.environment,
                Some(variant),
                &prepared.upstream_digests,
                &item.secret_revisions,
            )
            .map_err(|message| MmError::Build { message })?;
            let earlier_image = can_intra_reuse
                .then(|| {
                    built
                        .by_fingerprint
                        .get(&fingerprint)
                        .and_then(|index| built.images.get(*index))
                        .cloned()
                })
                .flatten();
            if earlier_image.is_none()
                && can_intra_reuse
                && !wave_leaders.insert(fingerprint.clone())
            {
                deferred.push(DeferredReuse {
                    slot_index,
                    resolved_index,
                    unit_index: item.unit_index,
                    variant_index,
                    fingerprint,
                    dependencies: prepared.dependencies,
                });
            } else {
                primary.push(PreparedVariant {
                    slot_index,
                    resolved_index,
                    unit_index: item.unit_index,
                    variant_index,
                    prepared,
                    fingerprint,
                    can_intra_reuse,
                    reuse_previous: earlier_image,
                });
            }
        }
    }
    Ok((primary, deferred))
}

fn record_completed(
    completed: CompletedVariant,
    built: &mut BuiltSoFar,
    slots: &mut [Option<SlotOutput>],
) -> Result<(), MmError> {
    let index = built.images.len();
    if completed.can_intra_reuse {
        built
            .by_fingerprint
            .entry(completed.fingerprint)
            .or_insert(index);
    }
    built.images.push(completed.image.clone());
    let slot = slots
        .get_mut(completed.slot_index)
        .ok_or_else(|| MmError::Build {
            message: "internal build slot index out of bounds".to_owned(),
        })?;
    *slot = Some(SlotOutput {
        image: completed.image,
        dependencies: completed.dependencies,
    });
    Ok(())
}

fn variant_slot_offsets(units: &[ImageBuildUnitPlan]) -> (Vec<usize>, usize) {
    let mut offsets = Vec::with_capacity(units.len());
    let mut total = 0_usize;
    for unit in units {
        offsets.push(total);
        total += unit.variants.len();
    }
    (offsets, total)
}

fn collect_ordered_outputs(
    slots: Vec<Option<SlotOutput>>,
) -> Result<(Vec<BuiltImage>, Vec<ResolvedBuildDependency>), MmError> {
    let mut images = Vec::with_capacity(slots.len());
    let mut dependencies = Vec::new();
    for slot in slots {
        let output = slot.ok_or_else(|| MmError::Build {
            message: "image build finished with an incomplete variant slot".to_owned(),
        })?;
        images.push(output.image);
        dependencies.extend(output.dependencies);
    }
    Ok((images, dependencies))
}
