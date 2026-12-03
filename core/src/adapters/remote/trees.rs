//! Taking away the trees of commits a host no longer needs. A tree is
//! first renamed aside, under the lock a plan takes a tree up with, and
//! removed afterwards; what a removal left behind goes on the next prune.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::git::{CHECKOUT_MARKER, ProjectRepositories, trees_held};
use crate::domain::error::MmError;
use crate::domain::workspace::ProjectId;

const RETIRED: &str = ".retired-";
const STAGING: &str = ".staging-";
/// A staging tree this old belongs to no export that still runs.
const STAGING_ABANDONED: Duration = Duration::from_secs(60 * 60);

impl ProjectRepositories {
    /// The names of an environment's complete commit trees, newest used
    /// first.
    #[must_use]
    pub fn tree_names(&self, project: ProjectId, environment: &str) -> Vec<String> {
        self.checkouts(project, environment)
            .iter()
            .filter_map(|tree| tree.file_name()?.to_str().map(str::to_owned))
            .filter(|name| name.len() == 12 && name.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .collect()
    }

    /// Moves the tree `name` aside, with the record of the bundle it came
    /// from, and returns where it went for removal. A tree used within
    /// `fresh` stays: a plan may have just taken it up.
    pub fn retire_tree(
        &self,
        project: ProjectId,
        environment: &str,
        name: &str,
        fresh: Duration,
    ) -> Result<Option<PathBuf>, MmError> {
        let tree = self.environment_trees(project, environment).join(name);
        let marker = tree.join(CHECKOUT_MARKER);
        let _held = trees_held();
        let used = std::fs::metadata(&marker)
            .and_then(|metadata| metadata.modified())
            .map_err(|source| io("reading the commit tree marker", &marker, source))?;
        let recent = !used.elapsed().is_ok_and(|age| age >= fresh);
        if recent {
            return Ok(None);
        }
        let commit = std::fs::read_to_string(&marker)
            .map_err(|source| io("reading the commit tree marker", &marker, source))?;
        let aside = self
            .environment_trees(project, environment)
            .join(format!("{RETIRED}{}", uuid::Uuid::new_v4()));
        std::fs::rename(&tree, &aside)
            .map_err(|source| io("moving aside the commit tree", &tree, source))?;
        let record = self.record_path(project, environment, commit.trim());
        match std::fs::remove_file(&record) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(%error, path = %record.display(), "could not remove the bundle record of a removed commit tree");
            }
        }
        Ok(Some(aside))
    }

    /// What an earlier prune or an export that stopped left in an
    /// environment's directory.
    #[must_use]
    pub fn leftover_trees(&self, project: ProjectId, environment: &str) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(self.environment_trees(project, environment)) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with(RETIRED)
                    || (name.starts_with(STAGING)
                        && entry
                            .metadata()
                            .and_then(|metadata| metadata.modified())
                            .is_ok_and(|modified| {
                                modified.elapsed().is_ok_and(|age| age > STAGING_ABANDONED)
                            }))
            })
            .map(|entry| entry.path())
            .collect()
    }
}

/// Removes trees moved aside and files left behind, one after another.
pub fn remove_trees(paths: &[PathBuf]) {
    for path in paths {
        let removed = if path.is_dir() {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        };
        match removed {
            Ok(()) => {
                tracing::info!(path = %path.display(), "removed a commit tree no deployment needs")
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "could not remove a commit tree; the next prune tries again");
            }
        }
    }
}

fn io(context: &str, path: &Path, source: std::io::Error) -> MmError {
    MmError::Io {
        context: format!("{context} {}", path.display()),
        source,
    }
}
