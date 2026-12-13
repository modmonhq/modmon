//! A stack's volumes in the host's storage locations.
//!
//! The Compose files keep saying `db-cold:/var/lib/db/cold`. On a host whose
//! policy declares the location the project names, the overlay gives the
//! volume an engine volume that binds its directory in that location. On
//! this machine, which has no host policy, every volume stays where the
//! engine keeps volumes.

use serde_yaml_ng::Value;

use super::*;
use crate::domain::storage_location::{CONTAINER_LABEL, LocatedVolume, VOLUME_LABEL};

/// The located volumes of `stack_name` that a service of `sources` mounts.
pub(super) fn of_stack(
    document: &ConfigDocument,
    environment: &str,
    stack_name: &str,
    sources: &[CompiledComposeSource],
) -> Result<Vec<LocatedVolume>, MmError> {
    let (Some(host), Some(stack)) = (
        document.config.host_locations.as_ref(),
        document.config.stacks.get(stack_name),
    ) else {
        return Ok(Vec::new());
    };
    let placed = stack
        .volumes
        .keys()
        .filter_map(|volume| Some((volume, stack.volume_location(volume, environment)?)))
        .collect::<Vec<_>>();
    if placed.is_empty() {
        return Ok(Vec::new());
    }
    let mut models = Vec::with_capacity(sources.len());
    for source in sources {
        let invalid = |cause: serde_yaml_ng::Error| MmError::Environment {
            message: format!("Compose file '{}': {cause}", source.manifest.path.display()),
        };
        let mut model: Value = serde_yaml_ng::from_slice(&source.bytes).map_err(invalid)?;
        model.apply_merge().map_err(invalid)?;
        models.push(model);
    }
    let users = super::shared_volumes::volume_users(&models);
    let mut located = Vec::new();
    for (volume, location) in placed {
        let Some(services) = users.get(volume) else {
            continue;
        };
        let refusal = |problem: String| MmError::Remote {
            code: "MM_STORAGE_LOCATION",
            message: format!(
                "stacks.{stack_name}.volumes.{volume} places the volume in storage location '{location}' for environment '{environment}', but {problem}"
            ),
        };
        let state = host.locations.get(location).ok_or_else(|| {
            refusal(format!(
                "this host declares no such location. A host admin adds it under `storage.locations` in /etc/mm/host.yaml{}",
                declared(host)
            ))
        })?;
        located.push(
            LocatedVolume::place(
                (document.config.project.id, environment, stack_name),
                volume,
                state,
                services.iter().cloned().collect(),
            )
            .map_err(|problem| refusal(format!("on this host {problem}")))?,
        );
    }
    Ok(located)
}

fn declared(host: &crate::domain::storage_location::HostLocations) -> String {
    if host.locations.is_empty() {
        return "; it declares none".to_owned();
    }
    format!(
        "; it declares {}",
        host.locations
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// The labels of a located volume's engine volume: what it holds, and
/// whose it is.
pub(super) fn volume_labels(
    document: &ConfigDocument,
    environment: &str,
    stack: &str,
    volume: &LocatedVolume,
) -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            VOLUME_LABEL.to_owned(),
            format!("{stack}/{}", volume.volume),
        ),
        (
            crate::domain::ownership::LABEL_PROJECT_ID.to_owned(),
            document.config.project.id.0.to_string(),
        ),
        (
            crate::domain::ownership::LABEL_ENVIRONMENT.to_owned(),
            environment.to_owned(),
        ),
    ])
}

/// The label of each service that mounts a located volume: the locations
/// it needs, so `mmd` can start it once they are mounted.
pub(super) fn service_labels(located: &[LocatedVolume]) -> BTreeMap<String, (String, String)> {
    let mut needs = BTreeMap::<&str, BTreeSet<&str>>::new();
    for volume in located {
        for service in &volume.services {
            needs
                .entry(service)
                .or_default()
                .insert(volume.location.as_str());
        }
    }
    needs
        .into_iter()
        .map(|(service, locations)| {
            (
                service.to_owned(),
                (
                    CONTAINER_LABEL.to_owned(),
                    locations.into_iter().collect::<Vec<_>>().join(","),
                ),
            )
        })
        .collect()
}
