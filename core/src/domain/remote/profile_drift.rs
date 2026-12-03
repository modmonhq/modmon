//! Containers that run under another AppArmor profile than a new container
//! of their service would get, and containers whose profile the kernel has
//! not loaded.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_yaml_ng::Value;

use super::ContainerAppArmor;
use crate::domain::diagnostic::Diagnostic;

const DOCKER_DEFAULT: &str = "docker-default";
const PODMAN_DEFAULT_PREFIX: &str = "containers-default";
const UNCONFINED: &str = "unconfined";
const NAMED_AT_MOST: usize = 5;

/// The profile an engine gives a container whose service names none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineProfile {
    /// Docker Engine's own, `docker-default`.
    Docker,
    /// Rootful Podman: `apparmor_profile` as containers.conf sets it, empty
    /// for Podman's own `containers-default-<version>`.
    Podman(String),
}

/// One container and the profile its engine recorded when it created it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContainerProfile {
    pub container: String,
    /// The Compose service it belongs to, when Compose created it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    pub profile: String,
}

/// A service whose containers a deployment creates again because they run
/// under another AppArmor profile than a new one gets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProfileDrift {
    pub stack: String,
    pub service: String,
    /// The profile its containers run under.
    pub recorded: String,
    /// The profile a new container gets; empty for Podman's own.
    pub expected: String,
}

impl ProfileDrift {
    /// The change, as a plan line.
    #[must_use]
    pub fn line(&self) -> String {
        let expected = if self.expected.is_empty() {
            "Podman's default".to_owned()
        } else {
            self.expected.clone()
        };
        format!(
            "recreates {} of stack {}: its containers run under AppArmor profile {}, new ones get {expected}",
            self.service, self.stack, self.recorded
        )
    }
}

/// What a service's Compose definition says about its AppArmor profile.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceConfinement {
    /// The profile its `security_opt` names with `apparmor=` or `apparmor:`.
    pub apparmor: Option<String>,
    pub privileged: bool,
}

/// The confinement of every service of `files`, Compose files in the order
/// Compose applies them, each parsed with its YAML merge keys applied.
#[must_use]
pub fn service_confinement(files: Vec<Value>) -> BTreeMap<String, ServiceConfinement> {
    let mut services = BTreeMap::<String, ServiceConfinement>::new();
    for mut model in files {
        if let Some(compose) = model.as_mapping_mut() {
            crate::domain::compose_extends::resolve_extends(compose);
        }
        let Some(listed) = model.get("services").and_then(Value::as_mapping) else {
            continue;
        };
        for (name, service) in listed {
            let Some(name) = name.as_str() else {
                continue;
            };
            let entry = services.entry(name.to_owned()).or_default();
            if let Some(profile) = super::shared_pid::apparmor_option(service) {
                entry.apparmor = Some(profile);
            }
            if let Some(privileged) = service.get("privileged").and_then(Value::as_bool) {
                entry.privileged = privileged;
            }
        }
    }
    services
}

/// The services of stack `stack` whose containers run under another
/// profile than a new container gets from `engine` and `services`, one
/// entry each. A container the engine confined with no profile, one of a
/// service the files do not list or run privileged, and a service whose
/// new profile the kernel (`loaded`, as
/// `/sys/kernel/security/apparmor/profiles` lists them) has not loaded
/// count as none: creating it again would not change or would not start it.
#[must_use]
pub fn profile_drift(
    stack: &str,
    containers: &[ContainerProfile],
    services: &BTreeMap<String, ServiceConfinement>,
    engine: &EngineProfile,
    loaded: &str,
) -> Vec<ProfileDrift> {
    let mut drifted = BTreeMap::<String, ProfileDrift>::new();
    for container in containers {
        let Some(service) = container.service.as_deref() else {
            continue;
        };
        let Some(confinement) = services.get(service) else {
            continue;
        };
        if container.profile.is_empty() || confinement.privileged {
            continue;
        }
        let expected = match (&confinement.apparmor, engine) {
            (Some(named), _) => named.as_str(),
            (None, EngineProfile::Docker) => DOCKER_DEFAULT,
            (None, EngineProfile::Podman(configured)) => configured.as_str(),
        };
        if matches(&container.profile, expected) || !startable(expected, engine, loaded) {
            continue;
        }
        drifted
            .entry(service.to_owned())
            .or_insert_with(|| ProfileDrift {
                stack: stack.to_owned(),
                service: service.to_owned(),
                recorded: container.profile.clone(),
                expected: expected.to_owned(),
            });
    }
    drifted.into_values().collect()
}

/// The containers whose profile the kernel (`loaded`) has not loaded, so
/// they do not start again once stopped. The engines' own defaults and
/// `unconfined` are left out: the engine loads its default itself.
#[must_use]
pub fn unloaded_profiles(containers: Vec<ContainerProfile>, loaded: &str) -> Vec<ContainerProfile> {
    containers
        .into_iter()
        .filter(|container| {
            !container.profile.is_empty()
                && !engine_loads(&container.profile)
                && !ContainerAppArmor::is_loaded(loaded, &container.profile)
        })
        .collect()
}

/// What `mm doctor` says about the containers of `node` that run under a
/// profile the kernel has not loaded.
#[must_use]
pub fn unloaded_profile_diagnostic(
    node: &str,
    containers: &[ContainerProfile],
) -> Option<Diagnostic> {
    if containers.is_empty() {
        return None;
    }
    let mut named = containers
        .iter()
        .take(NAMED_AT_MOST)
        .map(|container| format!("{} ({})", container.container, container.profile))
        .collect::<Vec<_>>();
    if containers.len() > NAMED_AT_MOST {
        named.push(format!("{} more", containers.len() - NAMED_AT_MOST));
    }
    Some(
        Diagnostic::error(
            "MM_APPARMOR_PROFILE",
            format!(
                "{} container(s) on '{node}' run under an AppArmor profile the kernel has not loaded, and do not start again once stopped, after a reboot for one: {}",
                containers.len(),
                named.join(", ")
            ),
        )
        .with_help(
            "`mm deploy plan` and its apply create the environment's containers again under the host's profile; `mm service recreate SERVICE` does it for one service now. To keep the profile, load it on the host: `apparmor_parser --replace /etc/apparmor.d/PROFILE`",
        ),
    )
}

fn matches(recorded: &str, expected: &str) -> bool {
    if expected.is_empty() {
        return recorded.starts_with(PODMAN_DEFAULT_PREFIX);
    }
    recorded == expected
}

fn startable(expected: &str, engine: &EngineProfile, loaded: &str) -> bool {
    expected.is_empty()
        || expected == UNCONFINED
        || (expected == DOCKER_DEFAULT && *engine == EngineProfile::Docker)
        || ContainerAppArmor::is_loaded(loaded, expected)
}

fn engine_loads(profile: &str) -> bool {
    profile == UNCONFINED || profile == DOCKER_DEFAULT || profile.starts_with(PODMAN_DEFAULT_PREFIX)
}
