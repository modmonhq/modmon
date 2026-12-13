use std::collections::BTreeMap;

use serde_yaml_ng::Value;

use super::*;
use crate::domain::shared_storage::{VolumeName, volume_directory};
use crate::domain::storage_location::{LocationChoice, check_location_name};

/// `stacks.<stack>.volumes.<volume>.location`: each names a location by a
/// name a host may declare, for environments that exist and run on a
/// remote host, and each volume is a top-level volume of the stack that
/// mm may place (no `external`, `name`, `driver`, or `driver_opts`), and
/// not a shared volume too.
pub(super) fn validate_storage_locations(
    context: &ValidationContext<'_>,
    report: &mut ValidationReport,
) {
    let document = context.document;
    for (stack_name, stack) in &document.config.stacks {
        let placed = stack
            .volumes
            .iter()
            .filter_map(|(volume, config)| Some((volume, config.location.as_ref()?)))
            .collect::<Vec<_>>();
        if placed.is_empty() {
            continue;
        }
        let declared = super::shared_volumes::compose_models(document, stack).map(|models| {
            let mut declared = BTreeMap::<String, Value>::new();
            for model in &models {
                if let Some(volumes) = model.get("volumes").and_then(Value::as_mapping) {
                    for (name, volume) in volumes {
                        if let Some(name) = name.as_str() {
                            declared.insert(name.to_owned(), volume.clone());
                        }
                    }
                }
            }
            declared
        });
        for (volume, choice) in placed {
            let key = format!("stacks.{stack_name}.volumes.{volume}");
            let mut problems = choice_problems(document, &key, choice);
            if stack.shared_volumes.contains(volume) {
                problems.push(format!(
                    "{key}.location places '{volume}' in a storage location, and stacks.{stack_name}.shared-volumes lists it too. A volume is either shared between a cluster's nodes or kept in one host's location; take it out of one of them"
                ));
            }
            if let Err(problem) = volume_directory(
                document.config.project.id,
                context.environment,
                &VolumeName::new(stack_name, volume),
            ) {
                problems.push(format!("{key}: {problem}"));
            }
            if let Some(declared) = &declared {
                problems.extend(compose_problems(
                    &key,
                    stack_name,
                    volume,
                    declared.get(volume),
                ));
            }
            for problem in problems {
                report.push(
                    Diagnostic::error("MM_STORAGE_LOCATION", problem)
                        .at_path(document.source("stacks")),
                );
            }
        }
    }
}

fn choice_problems(document: &ConfigDocument, key: &str, choice: &LocationChoice) -> Vec<String> {
    let mut problems = choice
        .names()
        .filter_map(|name| check_location_name(name).err())
        .map(|problem| format!("{key}.location: {problem}"))
        .collect::<Vec<_>>();
    if let LocationChoice::PerEnvironment(names) = choice {
        for environment in names.keys() {
            if !document.config.environments.contains_key(environment) {
                problems.push(format!(
                    "{key}.location names environment '{environment}', which mm.yaml does not declare"
                ));
            } else if document.config.on_local_target(environment) {
                problems.push(format!(
                    "{key}.location names environment '{environment}', which runs on this machine. Storage locations belong to remote hosts: on this machine every volume stays where the engine keeps volumes. Take '{environment}' out of the mapping"
                ));
            }
        }
    }
    problems
}

fn compose_problems(key: &str, stack: &str, volume: &str, declared: Option<&Value>) -> Vec<String> {
    let Some(declared) = declared else {
        return vec![format!(
            "{key} places '{volume}' in a storage location, and no Compose file of stack '{stack}' declares a top-level volume of that name. Add `volumes: {{{volume}: {{}}}}` to the stack's Compose file and mount it in a service as `{volume}:/path`"
        )];
    };
    ["external", "name", "driver", "driver_opts"]
        .into_iter()
        .filter(|field| declared.get(*field).is_some())
        .map(|field| {
            format!(
                "volume '{volume}' of stack '{stack}' sets `{field}` in its Compose file, and {key}.location says where the host keeps it. Remove `{field}`, or remove the location to keep the volume as the Compose file says"
            )
        })
        .collect()
}

/// With a copy of a host's policy: each location an environment places a
/// volume in has to be one the host declares.
pub(crate) fn location_diagnostics(
    document: &ConfigDocument,
    environment: &str,
    path: &std::path::Path,
    policy: &crate::domain::host_policy::HostPolicy,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    for (stack_name, stack) in &document.config.stacks {
        for volume in stack.volumes.keys() {
            let Some(location) = stack.volume_location(volume, environment) else {
                continue;
            };
            if policy.storage.locations.contains_key(location) {
                continue;
            }
            let declared = policy.storage.locations.keys().cloned().collect::<Vec<_>>();
            diagnostics.push(
                Diagnostic::error(
                    "MM_STORAGE_LOCATION",
                    format!(
                        "stacks.{stack_name}.volumes.{volume} places the volume in storage location '{location}' for environment '{environment}', and this host policy declares {}",
                        if declared.is_empty() {
                            "no storage locations".to_owned()
                        } else {
                            format!("only {}", declared.join(", "))
                        }
                    ),
                )
                .at_path(path),
            );
        }
    }
    diagnostics
}
