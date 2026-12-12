//! What a host says about its storage locations: whether each is mounted,
//! its free space, and the volumes of one environment it holds.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::domain::diagnostic::Diagnostic;
use crate::domain::host_disk::{DiskFill, DiskSpace};

/// One storage location as a host found it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub struct LocationStatus {
    pub name: String,
    /// The path the host's policy declares.
    pub path: String,
    pub require_mount: bool,
    /// Whether the path is a mount point now.
    pub mounted: bool,
    /// Why the location cannot hold volumes now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    /// The environment's volumes in this location.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<LocatedVolumeStatus>,
}

/// One located volume's directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub struct LocatedVolumeStatus {
    pub stack: String,
    pub volume: String,
    pub path: String,
    /// Disk space the files take; absent when the request asked for no
    /// sizes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<u64>,
}

impl LocationStatus {
    /// One line about the location: where it is, whether it is mounted,
    /// and how full it is.
    #[must_use]
    pub fn line(&self) -> String {
        let mut line = format!("{} at {}", self.name, self.path);
        if let Some(problem) = &self.problem {
            line.push_str(&format!(": {problem}"));
            return line;
        }
        line.push_str(if self.mounted {
            ", mounted"
        } else if self.require_mount {
            ", NOT MOUNTED"
        } else {
            ", a plain directory"
        });
        if let (Some(free), Some(total)) = (self.free_bytes, self.total_bytes) {
            line.push_str(&format!(
                ", {} free of {}",
                crate::domain::host_disk::size(free),
                crate::domain::host_disk::size(total)
            ));
        }
        line
    }
}

/// What is wrong with a host's storage locations: one that cannot hold
/// volumes now, and one whose disk is nearly full.
#[must_use]
pub fn location_diagnostics(host: &str, locations: &[LocationStatus]) -> Vec<Diagnostic> {
    let mut problems = Vec::new();
    for location in locations {
        if let Some(problem) = &location.problem {
            let diagnostic = if location.volumes.is_empty() {
                Diagnostic::warning(
                    "MM_STORAGE_LOCATION",
                    format!(
                        "storage location '{}' on '{host}': {problem}",
                        location.name
                    ),
                )
            } else {
                Diagnostic::error(
                    "MM_STORAGE_LOCATION",
                    format!(
                        "storage location '{}' on '{host}' holds volumes of this environment, and {problem}",
                        location.name
                    ),
                )
            };
            problems.push(diagnostic.with_help(
                "the host's /etc/mm/host.yaml declares it under `storage.locations`; until it is usable, plans that place a volume there are refused and containers that use one wait",
            ));
            continue;
        }
        let (Some(free), Some(total)) = (location.free_bytes, location.total_bytes) else {
            continue;
        };
        let disk = DiskSpace {
            paths: vec![location.path.clone()],
            total_bytes: total,
            available_bytes: free,
        };
        if disk.fill() != DiskFill::Fine {
            problems.push(Diagnostic::warning(
                "MM_STORAGE_LOCATION_FULL",
                format!(
                    "storage location '{}' on '{host}' is nearly full: {}",
                    location.name,
                    disk.describe()
                ),
            ));
        }
    }
    problems
}
