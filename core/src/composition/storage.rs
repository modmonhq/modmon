//! Wiring for shared volumes: what `mmd` owns on its own host as a node of
//! a cluster target, and the reads and the one delete a client asks for.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::Arc;

use super::{RemoteIdentity, remote_environment_as, resolve_runtime};
use crate::adapters::config::ConfigLoader;
use crate::adapters::process::TokioProcessRunner;
use crate::adapters::remote::DaemonConfig;
use crate::adapters::shared_storage::{HostSharedStorage, StorageKeeper};
use crate::app::ports::{MeshHost, RemoteRequestContext, SharedStorageHost};
use crate::app::{RemoteEnvironment, SharedStorageNode, StorageScope, WorkspaceSelection};
use crate::domain::config::resolve_environment;
use crate::domain::error::MmError;
use crate::domain::shared_storage::{StorageReport, VolumeDeletePlan, VolumeDeleted, VolumeName};

/// The host's shared storage: its directories, mounts, and firewall rules.
#[must_use]
pub fn shared_storage_host(config: &DaemonConfig) -> Arc<dyn SharedStorageHost> {
    Arc::new(
        HostSharedStorage::new(Arc::new(TokioProcessRunner), super::mesh_host(config))
            .for_engine(config.host_runtime()),
    )
}

/// What the daemon does for shared volumes on its own host.
#[must_use]
pub fn shared_storage(config: &DaemonConfig) -> SharedStorageNode {
    SharedStorageNode::new(shared_storage_host(config), super::mesh_host(config))
}

/// Starts the containers that could not start while the storage node was
/// away, once [`StorageKeeper::run`] is spawned. It looks at the engine
/// setup installed on the host.
#[must_use]
pub fn storage_keeper(config: &DaemonConfig) -> Arc<StorageKeeper> {
    StorageKeeper::new(
        super::mesh::host_engine(config),
        shared_storage_host(config),
        super::mesh_host(config),
    )
}

/// Starts the containers that could not start while one of the host's
/// storage locations was not mounted, once [`LocationKeeper::run`] is
/// spawned.
#[must_use]
pub fn location_keeper(
    config: &DaemonConfig,
) -> Arc<crate::adapters::storage_location::LocationKeeper> {
    crate::adapters::storage_location::LocationKeeper::new(
        super::mesh::host_engine(config),
        config.host_policy_path().to_path_buf(),
    )
}

/// The node that keeps the shared volumes of the repo target `target`:
/// `cluster.storage`, or its first node. `None` for a target that names
/// one host.
pub(super) fn storage_node(
    document: &crate::domain::config::ConfigDocument,
    target: &str,
) -> Option<String> {
    document
        .config
        .targets
        .get(target)
        .filter(|repo| repo.is_cluster())
        .and_then(|repo| repo.storage_node().map(str::to_owned))
}

/// The mesh address of every node this host's mesh knows, its own under
/// `node`: where a node mounts shared volumes from.
pub(super) fn mesh_addresses(
    mesh: Option<&dyn MeshHost>,
    node: &str,
) -> Result<BTreeMap<String, Ipv4Addr>, MmError> {
    let Some(state) = mesh.map(MeshHost::stored).transpose()?.flatten() else {
        return Ok(BTreeMap::new());
    };
    let mut addresses = state.peer_addresses();
    addresses.insert(node.to_owned(), state.address);
    Ok(addresses)
}

pub(super) fn node(storage: Option<&SharedStorageNode>) -> Result<&SharedStorageNode, MmError> {
    storage.ok_or_else(|| MmError::Environment {
        message: "this daemon does not keep shared volumes".to_owned(),
    })
}

/// What this host says about shared storage on `storage_node` (none on a
/// target that names one host) and about its storage locations.
pub(super) async fn status_here(
    storage: Option<&SharedStorageNode>,
    policy: Option<&Path>,
    context: &RemoteRequestContext,
    (storage_node, sizes): (&str, bool),
) -> Result<crate::domain::shared_storage::StorageNodeStatus, MmError> {
    let mut status = if storage_node.is_empty() {
        crate::domain::shared_storage::StorageNodeStatus::default()
    } else {
        node(storage)?
            .status(scope(context), storage_node, sizes)
            .await?
    };
    if let Some(locations) = super::runtimes::host_locations(policy)? {
        status.locations = crate::adapters::storage_location::location_statuses(
            locations,
            context.scope.project_id,
            context.scope.environment.clone(),
            sizes,
        )
        .await?;
        status.mounted.retain(|name| {
            !status.locations.iter().any(|location| {
                location
                    .volumes
                    .iter()
                    .any(|volume| volume.stack == name.stack && volume.volume == name.volume)
            })
        });
    }
    Ok(status)
}

/// The location of this host that keeps `name`, if one does.
fn located_here(
    policy: Option<&Path>,
    context: &RemoteRequestContext,
    name: &VolumeName,
) -> Result<Option<(String, std::path::PathBuf, String)>, MmError> {
    let Some(host) = super::runtimes::host_locations(policy)? else {
        return Ok(None);
    };
    let scope = (context.scope.project_id, context.scope.environment.as_str());
    Ok(crate::adapters::storage_location::located_directory(
        &host, scope, name,
    ))
}

/// What deleting `name` here removes: its directory in one of this
/// host's storage locations, or else the shared volume this node keeps.
pub(super) async fn plan_delete_here(
    storage: Option<&SharedStorageNode>,
    policy: Option<&Path>,
    context: &RemoteRequestContext,
    name: &VolumeName,
) -> Result<VolumeDeletePlan, MmError> {
    let Some((location, root, directory)) = located_here(policy, context, name)? else {
        return node(storage)?.plan_delete(scope(context), name).await;
    };
    let engine = crate::adapters::storage_location::LocatedVolumes::new(
        Arc::new(TokioProcessRunner),
        context.scope.runtime,
    );
    let project = (context.scope.project_id, context.scope.environment.as_str());
    let users = engine.users(project, name).await?;
    let host = context
        .scope
        .node
        .clone()
        .unwrap_or_else(|| context.scope.target.clone());
    if !users.is_empty() {
        return Err(MmError::Remote {
            code: "MM_STORAGE_IN_USE",
            message: format!(
                "container {} on '{host}' uses volume {name} in storage location '{location}'. Remove the services that mount it, or the volume from their Compose files, and deploy; then delete it",
                users.join(", ")
            ),
        });
    }
    let path = root.join(&directory);
    let counting = path.clone();
    let counted = tokio::task::spawn_blocking(move || {
        crate::adapters::shared_storage::count(
            &counting,
            std::time::Instant::now() + crate::adapters::shared_storage::COUNT_BUDGET,
        )
    })
    .await
    .map_err(|error| MmError::State {
        message: format!("counting the volume's files stopped: {error}"),
    })?;
    let path = path.to_string_lossy().into_owned();
    Ok(VolumeDeletePlan {
        plan_hash: VolumeDeletePlan::hash_of(project.0, project.1, &host, &path),
        node: host,
        stack: name.stack.clone(),
        volume: name.volume.clone(),
        path,
        bytes: counted.bytes,
        files: counted.files,
        counted: counted.complete,
        declared: false,
    })
}

/// Deletes `name` here once `plan_hash` is the hash its plan printed.
pub(super) async fn delete_here(
    storage: Option<&SharedStorageNode>,
    policy: Option<&Path>,
    context: &RemoteRequestContext,
    (name, plan_hash): (&VolumeName, &str),
) -> Result<VolumeDeleted, MmError> {
    let Some((_, root, directory)) = located_here(policy, context, name)? else {
        return node(storage)?.delete(scope(context), name, plan_hash).await;
    };
    let plan = plan_delete_here(storage, policy, context, name).await?;
    if plan.plan_hash != plan_hash {
        return Err(MmError::Security {
            message: format!(
                "plan {plan_hash} does not name deleting volume {name} on '{}'; run `mm target storage delete {}` again and use the hash it prints",
                plan.node, name.volume
            ),
        });
    }
    let engine = crate::adapters::storage_location::LocatedVolumes::new(
        Arc::new(TokioProcessRunner),
        context.scope.runtime,
    );
    let project = (context.scope.project_id, context.scope.environment.as_str());
    engine
        .delete(
            project,
            name,
            (&root, &directory),
            crate::adapters::runtime::VOLUME_HELPER_IMAGE,
        )
        .await?;
    Ok(VolumeDeleted {
        node: plan.node,
        stack: plan.stack,
        volume: plan.volume,
        path: plan.path,
    })
}

pub(super) fn scope(context: &RemoteRequestContext) -> StorageScope<'_> {
    StorageScope {
        node: context.scope.node.as_deref(),
        project: context.scope.project_id,
        environment: &context.scope.environment,
    }
}

/// The selected environment's remote hosts and the shared volumes its
/// checkout lists, for the commands about shared storage.
fn storage_environment(
    selection: &WorkspaceSelection,
    home: Option<&Path>,
    identity: RemoteIdentity,
) -> Result<(RemoteEnvironment, Vec<VolumeName>), MmError> {
    let runtime = resolve_runtime(
        &selection.start,
        home,
        selection.runtime,
        selection.target.as_deref(),
        selection.environment.as_deref(),
        false,
        true,
    )?;
    let environment =
        remote_environment_as(selection, home, runtime, identity)?.ok_or_else(|| {
            MmError::Environment {
                message: "the selected environment runs on this machine; shared volumes and storage locations belong to remote hosts, so pass --environment with an environment whose target is a remote host or lists nodes:"
                    .to_owned(),
            }
        })?;
    let document = ConfigLoader.load_from(&selection.start)?;
    let name = resolve_environment(&document, selection.environment.as_deref())?;
    let mut declared = Vec::new();
    for (stack, config) in &document.config.stacks {
        // A stack none of whose services is in the environment shares
        // nothing there.
        let active = document
            .config
            .modules
            .values()
            .flat_map(|module| module.services.values())
            .any(|service| &service.stack == stack && service.is_in_environment(&name));
        for volume in config.shared_volumes.iter().filter(|_| active) {
            let volume = VolumeName::new(stack, volume);
            if !declared.contains(&volume) {
                declared.push(volume);
            }
        }
    }
    Ok((environment, declared))
}

/// The shared storage of the selected environment's cluster target, for
/// `mm target storage status`, the terminal UI, and the MCP server alike.
/// `sizes` has the storage node count each volume's files.
pub(crate) async fn target_storage(
    selection: &WorkspaceSelection,
    home: Option<&Path>,
    identity: RemoteIdentity,
    sizes: bool,
) -> Result<StorageReport, MmError> {
    let (environment, declared) = storage_environment(selection, home, identity)?;
    environment.storage_report(&declared, sizes).await
}

/// What deleting the shared volume `volume` would remove. `stack` may be
/// left out when only one stack keeps a volume of that name.
pub(crate) async fn plan_volume_delete(
    selection: &WorkspaceSelection,
    home: Option<&Path>,
    (stack, volume, node): (Option<&str>, &str, Option<&str>),
) -> Result<VolumeDeletePlan, MmError> {
    let (environment, declared) = storage_environment(selection, home, RemoteIdentity::User)?;
    let name = volume_named(&environment, &declared, stack, volume).await?;
    let mut plan = environment
        .plan_volume_delete(&name, &declared, node)
        .await?;
    plan.declared = plan.declared || still_located(selection, &name)?;
    Ok(plan)
}

/// Whether the checkout still places `name` in a storage location for the
/// selected environment: the next deployment then creates it again.
fn still_located(selection: &WorkspaceSelection, name: &VolumeName) -> Result<bool, MmError> {
    let document = ConfigLoader.load_from(&selection.start)?;
    let environment = resolve_environment(&document, selection.environment.as_deref())?;
    Ok(document
        .config
        .stacks
        .get(&name.stack)
        .and_then(|stack| stack.volume_location(&name.volume, &environment))
        .is_some())
}

/// Deletes the shared volume once its plan was reviewed.
pub(crate) async fn delete_volume(
    selection: &WorkspaceSelection,
    home: Option<&Path>,
    (stack, volume, node): (Option<&str>, &str, Option<&str>),
    plan_hash: &str,
) -> Result<VolumeDeleted, MmError> {
    let (environment, declared) = storage_environment(selection, home, RemoteIdentity::User)?;
    let name = volume_named(&environment, &declared, stack, volume).await?;
    environment
        .delete_volume(&name, &declared, (plan_hash, node))
        .await
}

/// The volume a `delete` names: `stack` and `volume`, or the one volume
/// called `volume` among those the storage node keeps.
async fn volume_named(
    environment: &RemoteEnvironment,
    declared: &[VolumeName],
    stack: Option<&str>,
    volume: &str,
) -> Result<VolumeName, MmError> {
    if let Some(stack) = stack {
        return Ok(VolumeName::new(stack, volume));
    }
    let report = environment.storage_report(declared, false).await?;
    let located = report
        .nodes
        .iter()
        .filter_map(|node| node.status.as_ref())
        .flat_map(|status| &status.locations)
        .flat_map(|location| &location.volumes)
        .map(|kept| (kept.stack.as_str(), kept.volume.as_str()));
    let mut stacks = report
        .volumes
        .iter()
        .filter(|kept| kept.stored)
        .map(|kept| (kept.stack.as_str(), kept.volume.as_str()))
        .chain(located)
        .filter(|(_, kept)| *kept == volume)
        .map(|(stack, _)| stack)
        .collect::<Vec<_>>();
    stacks.sort_unstable();
    stacks.dedup();
    match stacks.as_slice() {
        [only] => Ok(VolumeName::new(only, volume)),
        [first, second, ..] => Err(MmError::Environment {
            message: format!(
                "stacks {first} and {second} each keep a volume '{volume}'; say which with `--stack`"
            ),
        }),
        _ => Err(MmError::Environment {
            message: format!(
                "target '{}' keeps no volume '{volume}' for this environment, shared or in a storage location; `mm target storage status` lists the ones it keeps",
                report.target
            ),
        }),
    }
}
