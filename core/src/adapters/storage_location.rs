//! The host's storage locations as `mmd` finds them: where each path
//! leads, whether a disk is mounted there, how full it is, and the
//! volume directories it holds.

use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::adapters::shared_storage::{COUNT_BUDGET, count, subdirectories};
use crate::domain::error::MmError;
use crate::domain::host_policy::HostPolicy;
use crate::domain::storage_location::{
    HostLocations, LocatedVolume, LocatedVolumeStatus, LocationState, LocationStatus,
    StorageLocation, check_location_path, mount_points,
};
use crate::domain::workspace::ProjectId;

#[path = "storage_location/engine.rs"]
mod engine;
#[path = "storage_location/keeper.rs"]
mod keeper;
pub use engine::{LocatedVolumes, located_directory};
pub use keeper::LocationKeeper;

const MOUNTINFO: &str = "/proc/self/mountinfo";

/// Every location `policy` declares, as this host finds it now.
pub fn inspect_locations(policy: &HostPolicy) -> HostLocations {
    let mountinfo = std::fs::read_to_string(MOUNTINFO).unwrap_or_default();
    let points = mount_points(&mountinfo);
    HostLocations {
        locations: policy
            .storage
            .locations
            .iter()
            .map(|(name, location)| (name.clone(), inspect(name, location, &points)))
            .collect(),
    }
}

/// One location: its path with symlinks resolved, checked again as a
/// location, and whether a file system is mounted right there.
#[must_use]
pub fn inspect(
    name: &str,
    location: &StorageLocation,
    mount_points: &std::collections::BTreeSet<PathBuf>,
) -> LocationState {
    let mut state = LocationState {
        name: name.to_owned(),
        path: location.path.clone(),
        require_mount: location.require_mount,
        resolved: None,
        mounted: false,
        problem: None,
    };
    let resolved = match std::fs::canonicalize(&location.path) {
        Ok(resolved) => resolved,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return state,
        Err(error) => {
            state.problem = Some(format!("'{}' cannot be read: {error}", location.path));
            return state;
        }
    };
    if let Err(problem) = check_location_path(&resolved.to_string_lossy()) {
        state.problem = Some(format!(
            "'{}' leads to '{}', which {problem}",
            location.path,
            resolved.display()
        ));
        return state;
    }
    if !resolved.is_dir() {
        state.problem = Some(format!("'{}' is not a directory", resolved.display()));
        return state;
    }
    state.mounted = mount_points.contains(&resolved);
    state.resolved = Some(resolved);
    state
}

/// What `mm target storage status` shows of each location: whether it is
/// mounted, its free space, and the volumes of `project`'s `environment`
/// in it. `sizes` counts each volume's files.
pub async fn location_statuses(
    locations: HostLocations,
    project: ProjectId,
    environment: String,
    sizes: bool,
) -> Result<Vec<LocationStatus>, MmError> {
    tokio::task::spawn_blocking(move || {
        let deadline = Instant::now() + COUNT_BUDGET;
        locations
            .locations
            .into_values()
            .map(|state| status(&state, project, &environment, sizes.then_some(deadline)))
            .collect::<Result<Vec<_>, _>>()
    })
    .await
    .map_err(|error| MmError::State {
        message: format!("looking at the storage locations stopped: {error}"),
    })?
}

fn status(
    state: &LocationState,
    project: ProjectId,
    environment: &str,
    deadline: Option<Instant>,
) -> Result<LocationStatus, MmError> {
    let mut status = LocationStatus {
        name: state.name.clone(),
        path: state.path.clone(),
        require_mount: state.require_mount,
        mounted: state.mounted,
        problem: state.usable().err(),
        free_bytes: None,
        total_bytes: None,
        volumes: Vec::new(),
    };
    let Ok(root) = state.usable() else {
        return Ok(status);
    };
    if let Ok(disk) = rustix::fs::statvfs(root) {
        status.free_bytes = Some(disk.f_bavail.saturating_mul(disk.f_frsize));
        status.total_bytes = Some(disk.f_blocks.saturating_mul(disk.f_frsize));
    }
    status.volumes = volumes(root, project, environment, deadline)?;
    Ok(status)
}

fn volumes(
    root: &Path,
    project: ProjectId,
    environment: &str,
    deadline: Option<Instant>,
) -> Result<Vec<LocatedVolumeStatus>, MmError> {
    let below = crate::domain::shared_storage::environment_directory(project, environment)
        .map_err(|message| MmError::Environment { message })?;
    let mut found = Vec::new();
    for (stack, path) in subdirectories(&root.join(below))? {
        for (volume, path) in subdirectories(&path)? {
            let counted = deadline.map(|deadline| count(&path, deadline));
            found.push(LocatedVolumeStatus {
                stack: stack.clone(),
                volume,
                path: path.to_string_lossy().into_owned(),
                bytes: counted.map(|counted| counted.bytes),
                files: counted.map(|counted| counted.files),
            });
        }
    }
    Ok(found)
}

/// Refuses to go on when `volume`'s location is no longer what the plan
/// found: its path leads elsewhere now, or its disk went away.
pub fn check_still_there(volume: &LocatedVolume) -> Result<(), MmError> {
    let refusal = |problem: String| MmError::Remote {
        code: "MM_STORAGE_LOCATION",
        message: format!(
            "volume '{}' lives in storage location '{}', but {problem}; nothing was started. Make a new plan once the location is back",
            volume.volume, volume.location
        ),
    };
    let resolved = std::fs::canonicalize(&volume.root)
        .map_err(|error| refusal(format!("{} cannot be read: {error}", volume.root.display())))?;
    if resolved != volume.root {
        return Err(refusal(format!(
            "{} leads to {} now",
            volume.root.display(),
            resolved.display()
        )));
    }
    if volume.require_mount {
        let mountinfo = std::fs::read_to_string(MOUNTINFO).map_err(|source| MmError::Io {
            context: format!("reading {MOUNTINFO}"),
            source,
        })?;
        if !mount_points(&mountinfo).contains(&volume.root) {
            return Err(refusal(format!(
                "{} is not a mount point now, so its disk is not mounted",
                volume.root.display()
            )));
        }
    }
    Ok(())
}

/// The engine command (after the program) that creates `volume`'s
/// directory.
#[must_use]
pub fn create_directory_arguments(volume: &LocatedVolume, image: &str) -> Vec<String> {
    helper_arguments(
        &volume.root,
        image,
        [
            "mkdir".to_owned(),
            "-p".to_owned(),
            "-m".to_owned(),
            "755".to_owned(),
            "--".to_owned(),
            format!("/location/{}", volume.directory),
        ],
    )
}

/// The engine command (after the program) that deletes the directory
/// `directory` below `root` with everything in it, and the project's,
/// environment's and stack's directories above it once they are empty.
#[must_use]
pub fn delete_directory_arguments(root: &Path, directory: &str, image: &str) -> Vec<String> {
    helper_arguments(
        root,
        image,
        [
            "sh".to_owned(),
            "-c".to_owned(),
            "rm -rf -- \"/location/$1\" && cd /location && { rmdir -p -- \"${1%/*}\" 2>/dev/null; true; }".to_owned(),
            "mm-location-helper".to_owned(),
            directory.to_owned(),
        ],
    )
}

/// A throwaway container from `image` that sees only the location at
/// `root`, with no network and no capability but to write where root's
/// permissions would not let it, running `command`.
fn helper_arguments(
    root: &Path,
    image: &str,
    command: impl IntoIterator<Item = String>,
) -> Vec<String> {
    [
        "run",
        "--rm",
        "--network",
        "none",
        "--cpus",
        "0.25",
        "--memory",
        "64m",
        "--pids-limit",
        "32",
        "--read-only",
        "--user",
        "0:0",
        "--cap-drop",
        "ALL",
        "--cap-add",
        "DAC_OVERRIDE",
        "--cap-add",
        "FOWNER",
        "--security-opt",
        "no-new-privileges",
        "--security-opt",
        "label=disable",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain([
        "--mount".to_owned(),
        format!("type=bind,source={},target=/location", root.display()),
        image.to_owned(),
    ])
    .chain(command)
    .collect()
}
