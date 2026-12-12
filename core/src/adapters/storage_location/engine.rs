//! A located volume as the engine has it: the engine volumes that hold
//! it, the containers that use them, and deleting it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::app::ports::{CommandSpec, ProcessRunner};
use crate::domain::error::MmError;
use crate::domain::ownership::{LABEL_ENVIRONMENT, LABEL_PROJECT_ID};
use crate::domain::runtime::RuntimeKind;
use crate::domain::shared_storage::{VolumeName, volume_directory};
use crate::domain::storage_location::{HostLocations, VOLUME_LABEL};
use crate::domain::workspace::ProjectId;

/// The location that holds `name`'s directory on this host, the location's
/// directory, and the volume's: `None` when no usable location has it.
#[must_use]
pub fn located_directory(
    host: &HostLocations,
    (project, environment): (ProjectId, &str),
    name: &VolumeName,
) -> Option<(String, PathBuf, String)> {
    let directory = volume_directory(project, environment, name).ok()?;
    host.locations.values().find_map(|state| {
        let root = state.usable().ok()?;
        let path = root.join(&directory);
        std::fs::symlink_metadata(&path)
            .is_ok_and(|metadata| metadata.is_dir())
            .then(|| (state.name.clone(), root.to_path_buf(), directory.clone()))
    })
}

pub struct LocatedVolumes {
    process: Arc<dyn ProcessRunner>,
    program: &'static str,
}

impl LocatedVolumes {
    #[must_use]
    pub fn new(process: Arc<dyn ProcessRunner>, runtime: RuntimeKind) -> Self {
        let program = match runtime {
            RuntimeKind::DockerCompose => "docker",
            RuntimeKind::PodmanCompose => "podman",
        };
        Self { process, program }
    }

    async fn run(&self, args: Vec<String>, timeout: Duration) -> Result<String, MmError> {
        let output = self
            .process
            .run(CommandSpec::new(self.program).args(args).timeout(timeout))
            .await?;
        if !output.success() {
            return Err(MmError::ProcessFailed {
                program: self.program.to_owned(),
                code: output.code,
                stderr: output.stderr.trim().to_owned(),
            });
        }
        Ok(output.stdout.to_string())
    }

    /// The engine volumes that hold `name` of `project`'s `environment`.
    async fn engine_volumes(
        &self,
        (project, environment): (ProjectId, &str),
        name: &VolumeName,
    ) -> Result<Vec<String>, MmError> {
        let listed = self
            .run(
                vec![
                    "volume".to_owned(),
                    "ls".to_owned(),
                    "--quiet".to_owned(),
                    "--filter".to_owned(),
                    format!("label={VOLUME_LABEL}={name}"),
                    "--filter".to_owned(),
                    format!("label={LABEL_PROJECT_ID}={}", project.0),
                    "--filter".to_owned(),
                    format!("label={LABEL_ENVIRONMENT}={environment}"),
                ],
                Duration::from_secs(30),
            )
            .await?;
        Ok(listed
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// The containers, running or not, that mount an engine volume of
    /// `name`.
    pub async fn users(
        &self,
        scope: (ProjectId, &str),
        name: &VolumeName,
    ) -> Result<Vec<String>, MmError> {
        let mut users = Vec::new();
        for volume in self.engine_volumes(scope, name).await? {
            let listed = self
                .run(
                    vec![
                        "ps".to_owned(),
                        "--all".to_owned(),
                        "--filter".to_owned(),
                        format!("volume={volume}"),
                        "--format".to_owned(),
                        "{{.Names}}".to_owned(),
                    ],
                    Duration::from_secs(30),
                )
                .await?;
            users.extend(
                listed
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_owned),
            );
        }
        users.sort();
        users.dedup();
        Ok(users)
    }

    /// Removes `name`'s engine volumes, then its directory below `root`
    /// with everything in it.
    pub async fn delete(
        &self,
        scope: (ProjectId, &str),
        name: &VolumeName,
        (root, directory): (&Path, &str),
        image: &str,
    ) -> Result<(), MmError> {
        for volume in self.engine_volumes(scope, name).await? {
            self.run(
                vec!["volume".to_owned(), "rm".to_owned(), volume],
                Duration::from_secs(60),
            )
            .await?;
        }
        self.run(
            super::delete_directory_arguments(root, directory, image),
            Duration::from_secs(600),
        )
        .await?;
        Ok(())
    }
}
