//! A host's disk: which per-commit trees `mmd` keeps, and when the
//! filesystems it writes to are nearly full.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::domain::diagnostic::Diagnostic;

/// How many of an environment's newest commit trees a host keeps when its
/// policy does not say.
pub const DEFAULT_KEEP_COMMITS: u32 = 3;
/// The most `keep-commits` may ask for.
pub const MAX_KEEP_COMMITS: u32 = 100;

const GIB: u64 = 1024 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;

/// The trees of `newest_first` that may go: all but the `keep` newest and
/// those of the commits in `needed`. Trees and commits are matched by the
/// tree's name, the first twelve characters of its commit.
#[must_use]
pub fn trees_to_remove(
    newest_first: &[String],
    needed: &BTreeSet<String>,
    keep: usize,
) -> Vec<String> {
    let needed = needed
        .iter()
        .map(|commit| commit.get(..12).unwrap_or(commit))
        .collect::<BTreeSet<_>>();
    newest_first
        .iter()
        .skip(keep)
        .filter(|tree| !needed.contains(tree.as_str()))
        .cloned()
        .collect()
}

/// One filesystem of a host and the paths of mm's on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiskSpace {
    pub paths: Vec<String>,
    pub total_bytes: u64,
    pub available_bytes: u64,
}

/// How close a filesystem is to full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskFill {
    Fine,
    NearlyFull,
    Full,
}

impl DiskSpace {
    /// Full with less than 1% (at most 256 MiB) left, nearly full with
    /// less than 10% (at most 5 GiB).
    #[must_use]
    pub fn fill(&self) -> DiskFill {
        let available = self.available_bytes;
        if available < (self.total_bytes / 100).min(256 * MIB) {
            DiskFill::Full
        } else if available < (self.total_bytes / 10).min(5 * GIB) {
            DiskFill::NearlyFull
        } else {
            DiskFill::Fine
        }
    }

    /// `/ and /var/lib/mm: 1.2 GiB of 29.4 GiB free`.
    #[must_use]
    pub fn describe(&self) -> String {
        format!(
            "{}: {} of {} free",
            self.paths.join(" and "),
            size(self.available_bytes),
            size(self.total_bytes)
        )
    }
}

pub(crate) fn size(bytes: u64) -> String {
    if bytes >= GIB {
        format!("{}.{} GiB", bytes / GIB, (bytes % GIB) * 10 / GIB)
    } else {
        format!("{} MiB", bytes / MIB)
    }
}

/// A line for each of a node's filesystems that is nearly full.
#[must_use]
pub fn disk_warnings(disks: &[DiskSpace]) -> Vec<String> {
    disks
        .iter()
        .filter_map(|disk| match disk.fill() {
            DiskFill::Fine => None,
            DiskFill::NearlyFull => Some(format!("disk nearly full, {}", disk.describe())),
            DiskFill::Full => Some(format!("disk full, {}", disk.describe())),
        })
        .collect()
}

/// What `mm doctor` says about a node's nearly full filesystems.
#[must_use]
pub fn disk_diagnostics(node: &str, disks: &[DiskSpace]) -> Vec<Diagnostic> {
    const HELP: &str = "mmd removes the trees of commits it no longer needs after each deployment and when it starts; `keep-commits` in /etc/mm/host.yaml sets how many recent ones stay. Images no container uses go with `docker image prune -a` or `podman image prune -a` on the node";
    disks
        .iter()
        .filter_map(|disk| match disk.fill() {
            DiskFill::Fine => None,
            DiskFill::NearlyFull => Some(Diagnostic::warning(
                "MM_NODE_DISK_NEARLY_FULL",
                format!("node '{node}': the disk is nearly full, {}", disk.describe()),
            )),
            DiskFill::Full => Some(Diagnostic::error(
                "MM_NODE_DISK_FULL",
                format!(
                    "node '{node}': the disk is full, {}; deployments and changes on the node fail until space is freed",
                    disk.describe()
                ),
            )),
        })
        .map(|diagnostic| diagnostic.with_help(HELP))
        .collect()
}
