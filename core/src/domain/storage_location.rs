//! Storage locations: directories a host declares in its policy, such as
//! the mount point of a second disk, and the named volumes a project places
//! there by the location's name.
//!
//! The host decides which locations exist and where they are; the project
//! only names one. A located volume is a directory below the location,
//! `<location>/<project id>/<environment>/<stack>/<volume>`, that the
//! engine mounts like any named volume, so the Compose files keep saying
//! `db-cold:/var/lib/db/cold`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::domain::workspace::ProjectId;

#[path = "storage_location/status.rs"]
mod status;
pub use status::{LocatedVolumeStatus, LocationStatus, location_diagnostics};

/// Engine volumes that hold a located volume start with this.
pub const ENGINE_VOLUME_PREFIX: &str = "mm-located-";
/// On an engine volume that holds a located volume: `<stack>/<volume>`.
pub const VOLUME_LABEL: &str = "io.mm.located-volume";
/// On a container that mounts a located volume: the locations it needs,
/// by name, separated by commas.
pub const CONTAINER_LABEL: &str = "io.mm.storage-locations";

/// Directories no location may be, hold, or be inside: the engines' state
/// and sockets, mm's own state and policy, and the kernel's file systems.
const NOT_A_LOCATION: [&str; 3] = ["/proc", "/sys", "/dev"];

/// `storage:` in the host policy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub struct HostStorage {
    /// The places a project may put a named volume, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub locations: BTreeMap<String, StorageLocation>,
}

/// One storage location of a host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub struct StorageLocation {
    /// An absolute path, usually a disk's mount point.
    pub path: String,
    /// Plan and start only while `path` is a mount point, so that nothing
    /// is written to the disk below it while the disk is away. On unless
    /// set to `false`.
    #[serde(default = "mount_required", skip_serializing_if = "is_true")]
    pub require_mount: bool,
}

const fn mount_required() -> bool {
    true
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_true(value: &bool) -> bool {
    *value
}

impl HostStorage {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.locations.is_empty()
    }

    pub fn validate(&self) -> Result<(), String> {
        let mut paths = BTreeMap::<&Path, &str>::new();
        for (name, location) in &self.locations {
            check_location_name(name)?;
            check_location_path(&location.path).map_err(|problem| {
                format!(
                    "storage location '{name}': path '{}' {problem}",
                    location.path
                )
            })?;
            let path = Path::new(location.path.trim());
            for (other_path, other) in &paths {
                if path.starts_with(other_path) || other_path.starts_with(path) {
                    return Err(format!(
                        "storage locations '{other}' and '{name}' overlap: one path holds the other. Give each location a directory of its own"
                    ));
                }
            }
            paths.insert(path, name);
        }
        Ok(())
    }
}

/// A location's name: what a project writes under `location:`.
pub fn check_location_name(name: &str) -> Result<(), String> {
    let mut bytes = name.bytes();
    let valid = name.len() <= 63
        && bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    if valid {
        Ok(())
    } else {
        Err(format!(
            "storage location name '{name}' must match [a-z][a-z0-9-]{{0,62}}"
        ))
    }
}

/// Whether a host may declare `path` as a location, by its text. `mmd`
/// checks it again once it resolves symlinks.
pub fn check_location_path(path: &str) -> Result<(), String> {
    let trimmed = path.trim();
    if trimmed != path {
        return Err("must not start or end with spaces".to_owned());
    }
    let path = Path::new(path);
    if !path.is_absolute()
        || path.components().any(|part| {
            matches!(
                part,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
    {
        return Err("must be an absolute path without `.` or `..`".to_owned());
    }
    if path == Path::new("/") {
        return Err(
            "is the root directory; declare a directory of its own, such as a disk's mount point"
                .to_owned(),
        );
    }
    if let Some(protected) = crate::domain::host_policy::protected(path) {
        return Err(format!(
            "holds or is inside {}, where the engines and mm keep their own state; declare a disk's mount point instead",
            protected.display()
        ));
    }
    match NOT_A_LOCATION
        .iter()
        .map(Path::new)
        .find(|kernel| path.starts_with(kernel))
    {
        Some(kernel) => Err(format!(
            "is inside {}, a file system the kernel provides; declare a disk's mount point instead",
            kernel.display()
        )),
        None => Ok(()),
    }
}

/// What a host found when it looked at one of its locations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocationState {
    pub name: String,
    /// The path the policy declares.
    pub path: String,
    pub require_mount: bool,
    /// The path with symlinks resolved; absent when it does not resolve.
    pub resolved: Option<PathBuf>,
    /// Whether the resolved path is a mount point.
    pub mounted: bool,
    /// Why the location cannot hold volumes now.
    pub problem: Option<String>,
}

impl LocationState {
    /// The directory volumes go below, or why there is none now.
    pub fn usable(&self) -> Result<&Path, String> {
        if let Some(problem) = &self.problem {
            return Err(problem.clone());
        }
        let resolved = self
            .resolved
            .as_deref()
            .ok_or_else(|| format!("'{}' does not exist on this host", self.path))?;
        if self.require_mount && !self.mounted {
            return Err(format!(
                "'{}' is not a mount point, so its disk is not mounted; mount it (and list it in /etc/fstab), or set `require-mount: false` for a location that is a plain directory",
                resolved.display()
            ));
        }
        Ok(resolved)
    }
}

/// Every location of the host a plan is made on, as it found them. Never
/// read from a file: `mmd` sets it from its policy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostLocations {
    pub locations: BTreeMap<String, LocationState>,
}

/// A named volume of a stack that lives in a storage location, as a plan
/// records it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub struct LocatedVolume {
    /// The volume's key in the Compose files.
    pub volume: String,
    pub location: String,
    /// The location's directory, symlinks resolved.
    pub root: PathBuf,
    /// The volume's directory below `root`:
    /// `<project id>/<environment>/<stack>/<volume>`.
    pub directory: String,
    pub engine_volume: String,
    pub require_mount: bool,
    /// The services of the stack that mount it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<String>,
}

impl LocatedVolume {
    /// Places `volume` of `stack` in `location`. The engine volume's name
    /// carries a digest of the directory, so a host never keeps using a
    /// volume that points somewhere else.
    pub fn place(
        (project, environment, stack): (ProjectId, &str, &str),
        volume: &str,
        location: &LocationState,
        services: Vec<String>,
    ) -> Result<Self, String> {
        let root = location.usable()?.to_path_buf();
        let directory = crate::domain::shared_storage::volume_directory(
            project,
            environment,
            &crate::domain::shared_storage::VolumeName::new(stack, volume),
        )?;
        let device = root.join(&directory);
        let digest = blake3::hash(device.as_os_str().as_encoded_bytes()).to_hex();
        let project_id = project.0.as_simple().to_string();
        let engine_volume = format!(
            "{ENGINE_VOLUME_PREFIX}{}-{}-{}-{}-{}",
            project_id.get(..12).unwrap_or(&project_id),
            environment.to_ascii_lowercase(),
            stack.to_ascii_lowercase(),
            volume.to_ascii_lowercase(),
            digest.get(..8).unwrap_or(&digest),
        );
        Ok(Self {
            volume: volume.to_owned(),
            location: location.name.clone(),
            root,
            directory,
            engine_volume,
            require_mount: location.require_mount,
            services,
        })
    }

    /// The line a plan shows for it.
    #[must_use]
    pub fn line(&self) -> String {
        format!(
            "{} in storage location '{}' ({})",
            self.volume,
            self.location,
            self.device().display()
        )
    }

    /// The volume's directory on the host.
    #[must_use]
    pub fn device(&self) -> PathBuf {
        self.root.join(&self.directory)
    }

    /// How the engine mounts it: the directory itself, bound.
    #[must_use]
    pub fn driver_opts(&self) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("type".to_owned(), "none".to_owned()),
            ("o".to_owned(), "bind".to_owned()),
            (
                "device".to_owned(),
                self.device().to_string_lossy().into_owned(),
            ),
        ])
    }
}

/// `location:` of a volume in `mm.yaml`: one location for every
/// environment that runs on a remote host, or one per environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum LocationChoice {
    Everywhere(String),
    PerEnvironment(BTreeMap<String, String>),
}

impl LocationChoice {
    /// The location for `environment`, if it has one.
    #[must_use]
    pub fn for_environment(&self, environment: &str) -> Option<&str> {
        match self {
            Self::Everywhere(name) => Some(name),
            Self::PerEnvironment(names) => names.get(environment).map(String::as_str),
        }
    }

    /// Every location name it mentions.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        let (one, many) = match self {
            Self::Everywhere(name) => (Some(name.as_str()), None),
            Self::PerEnvironment(names) => (None, Some(names.values().map(String::as_str))),
        };
        one.into_iter().chain(many.into_iter().flatten())
    }
}

/// `stacks.<stack>.volumes.<volume>` in `mm.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
#[schemars(deny_unknown_fields)]
pub struct StackVolumeConfig {
    /// The storage location of the host that keeps this volume, by the
    /// name the host's policy gives it under `storage.locations`: one name
    /// for every environment on a remote target, or a mapping from
    /// environment to name. Environments it leaves out, and every
    /// environment on this machine, keep the volume in the engine's
    /// default place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<LocationChoice>,
}

/// The mount points in the text of `/proc/self/mountinfo`, with the
/// kernel's octal escapes (`\040` for a space) undone.
#[must_use]
pub fn mount_points(mountinfo: &str) -> std::collections::BTreeSet<PathBuf> {
    mountinfo
        .lines()
        .filter_map(|line| line.split(' ').nth(4))
        .map(|point| PathBuf::from(unescape_mount_point(point)))
        .collect()
}

fn unescape_mount_point(point: &str) -> String {
    let bytes = point.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let octal = bytes.get(index + 1..index + 4).filter(|digits| {
            bytes[index] == b'\\' && digits.iter().all(|digit| (b'0'..=b'7').contains(digit))
        });
        match octal {
            Some(digits) => {
                let value = digits
                    .iter()
                    .fold(0u32, |value, digit| value * 8 + u32::from(digit - b'0'));
                out.push(u8::try_from(value).unwrap_or(b'?'));
                index += 4;
            }
            None => {
                out.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The locations a container waits for: one the engine could not start
/// because it could not mount a located volume, which its restart policy
/// says should run. A container someone stopped, or one that failed for
/// another reason, waits for nothing.
#[must_use]
pub fn waits_for(container: &crate::domain::shared_storage::WaitingContainer) -> Vec<String> {
    let stopped = matches!(container.state.as_str(), "created" | "exited");
    let restarts = matches!(
        container.restart_policy.as_str(),
        "always" | "unless-stopped" | "on-failure"
    );
    if !stopped || !restarts || !container.error.contains(ENGINE_VOLUME_PREFIX) {
        return Vec::new();
    }
    container
        .storage
        .split(',')
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}
