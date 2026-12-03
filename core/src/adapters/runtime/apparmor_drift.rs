//! The AppArmor profile each container of this host runs under, against the
//! one a new container gets (`domain::remote::profile_drift`).

use std::time::Duration;

use serde_json::Value;

use crate::adapters::runtime::inspect::inspect_labels;
use crate::adapters::runtime::project_services::{
    ContainerEngine, ONE_OFF_LABEL, SERVICE_LABEL, container_ids, inspect_containers,
};
use crate::domain::error::MmError;
use crate::domain::remote::{
    ContainerProfile, EngineProfile, ProfileDrift, profile_drift, service_confinement,
    unloaded_profiles,
};
use crate::domain::runtime::{RuntimeKind, RuntimeTarget};

const MAX_COMPOSE_FILE_BYTES: usize = 16 * 1024 * 1024;
const INSPECT_LIMIT: Duration = Duration::from_secs(30);

/// The services of `target`'s project whose containers run under another
/// profile than `kind`'s engine gives a new one here. Nothing where the
/// kernel does not run AppArmor, where the engine's default cannot be told,
/// or where a Compose file of the target cannot be read.
pub(crate) async fn drift(
    engine: &dyn ContainerEngine,
    kind: RuntimeKind,
    target: &RuntimeTarget,
) -> Result<Vec<ProfileDrift>, MmError> {
    let Some(loaded) = super::podman_apparmor::loaded_profiles() else {
        return Ok(Vec::new());
    };
    let Some(default) = engine_profile(kind) else {
        return Ok(Vec::new());
    };
    let Some(files) = compose_models(target) else {
        return Ok(Vec::new());
    };
    let containers = recorded(engine, Some(&target.project_name)).await?;
    Ok(profile_drift(
        &target.stack_name,
        &containers,
        &service_confinement(files),
        &default,
        &loaded,
    ))
}

/// Every container here whose profile the kernel has not loaded.
pub(crate) async fn unloaded(
    engine: &dyn ContainerEngine,
) -> Result<Vec<ContainerProfile>, MmError> {
    let Some(loaded) = super::podman_apparmor::loaded_profiles() else {
        return Ok(Vec::new());
    };
    Ok(unloaded_profiles(recorded(engine, None).await?, &loaded))
}

fn engine_profile(kind: RuntimeKind) -> Option<EngineProfile> {
    match kind {
        RuntimeKind::DockerCompose => Some(EngineProfile::Docker),
        RuntimeKind::PodmanCompose => rustix::process::geteuid()
            .is_root()
            .then(super::podman_apparmor::podman_default_profile)
            .flatten()
            .map(EngineProfile::Podman),
    }
}

fn compose_models(target: &RuntimeTarget) -> Option<Vec<serde_yaml_ng::Value>> {
    target
        .compose_files
        .iter()
        .map(|path| {
            let bytes =
                match crate::domain::path_policy::read_regular_file(path, MAX_COMPOSE_FILE_BYTES) {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) | Err(_) => return None,
                };
            let mut model = match serde_yaml_ng::from_slice::<serde_yaml_ng::Value>(&bytes) {
                Ok(model) => model,
                Err(_) => return None,
            };
            match model.apply_merge() {
                Ok(()) => Some(model),
                Err(_) => None,
            }
        })
        .collect()
}

/// The profile of every container of `project` (of the host, without one)
/// that is not a job's one-off container.
async fn recorded(
    engine: &dyn ContainerEngine,
    project: Option<&str>,
) -> Result<Vec<ContainerProfile>, MmError> {
    let ids = container_ids(engine, project, None).await?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let output = inspect_containers(engine, &ids, INSPECT_LIMIT).await?;
    let rows = serde_json::from_str::<Vec<Value>>(output.trim()).map_err(|error| {
        MmError::RuntimeResponse {
            message: format!(
                "{} returned invalid container inspect JSON: {error}",
                engine.engine_name()
            ),
        }
    })?;
    Ok(rows.iter().filter_map(container_profile).collect())
}

fn container_profile(row: &Value) -> Option<ContainerProfile> {
    let labels = inspect_labels(row).unwrap_or_default();
    if labels
        .get(ONE_OFF_LABEL)
        .is_some_and(|value| value.eq_ignore_ascii_case("true"))
    {
        return None;
    }
    let name = row["Name"]
        .as_str()
        .unwrap_or_default()
        .trim_start_matches('/');
    let id = row["Id"].as_str().unwrap_or_default();
    let container = if name.is_empty() { id } else { name };
    (!container.is_empty()).then(|| ContainerProfile {
        container: container.to_owned(),
        service: labels.get(SERVICE_LABEL).cloned(),
        profile: row["AppArmorProfile"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    })
}
