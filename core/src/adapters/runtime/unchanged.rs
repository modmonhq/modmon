//! Whether a Compose project already runs what its files would start
//! (`domain::rollout::unchanged`).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::adapters::runtime::project_services::{ContainerEngine, stack_containers};
use crate::app::ports::{CommandOutput, CommandSpec, ProcessRunner};
use crate::domain::error::MmError;
use crate::domain::rollout::{WantedService, service_images, stack_unchanged};
use crate::domain::runtime::RuntimeTarget;

/// One engine's way to check whether a Compose project already runs what
/// its files would start.
pub(crate) struct StackUnchanged<'a> {
    pub process: &'a dyn ProcessRunner,
    pub engine: &'a dyn ContainerEngine,
    pub program: &'a str,
    pub base: &'a (dyn Fn(Vec<String>) -> CommandSpec + Send + Sync),
}

impl StackUnchanged<'_> {
    /// Whether `target`'s project already runs what `compose` (the
    /// `compose --file ...` arguments) would start, with `counts[service]`
    /// containers of each service it names and one of every other;
    /// `leaving` are the ids of containers that are draining.
    pub(crate) async fn check(
        &self,
        target: &RuntimeTarget,
        mut compose: Vec<String>,
        hashes: BTreeMap<String, String>,
        counts: &BTreeMap<String, u32>,
        leaving: &[String],
    ) -> Result<bool, MmError> {
        compose.push("config".to_owned());
        let output = self
            .process
            .run(
                (self.base)(compose)
                    .interpolation_environment(&target.interpolation_environment)
                    .current_dir(&target.root)
                    .timeout(Duration::from_secs(45))
                    .internal_stdout(),
            )
            .await?;
        let output = self.ensure_success(output)?;
        let images = service_images(&output.stdout)
            .map_err(|message| MmError::RuntimeResponse { message })?;
        let tags = hashes
            .keys()
            .filter_map(|service| images.get(service).and_then(|(image, _)| image.clone()))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let Some(ids) = self.image_ids(&tags).await? else {
            return Ok(false);
        };
        let wanted = hashes
            .iter()
            .map(|(service, hash)| {
                let (image, always) = images.get(service).cloned().unwrap_or_default();
                WantedService {
                    service: service.clone(),
                    config_hash: hash.clone(),
                    count: counts.get(service).copied().unwrap_or(1),
                    image_id: image.and_then(|image| ids.get(&image).cloned()),
                    always_pulled: always,
                }
            })
            .collect::<Vec<_>>();
        let running = stack_containers(self.engine, &target.project_name, leaving).await?;
        Ok(stack_unchanged(&wanted, &running))
    }

    /// The engine's id of each image of `tags`; `None` when it lacks one.
    async fn image_ids(
        &self,
        tags: &[String],
    ) -> Result<Option<BTreeMap<String, String>>, MmError> {
        if tags.is_empty() {
            return Ok(Some(BTreeMap::new()));
        }
        let mut args = vec![
            "image".to_owned(),
            "inspect".to_owned(),
            "--format".to_owned(),
            "{{.Id}}".to_owned(),
        ];
        args.extend(tags.iter().cloned());
        let output = self
            .process
            .run((self.base)(args).timeout(Duration::from_secs(30)))
            .await?;
        if !output.success() {
            return Ok(None);
        }
        let ids = output
            .stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if ids.len() != tags.len() {
            return Ok(None);
        }
        Ok(Some(tags.iter().cloned().zip(ids).collect()))
    }

    fn ensure_success(&self, output: CommandOutput) -> Result<CommandOutput, MmError> {
        if output.success() {
            return Ok(output);
        }
        Err(MmError::ProcessFailed {
            program: self.program.to_owned(),
            code: output.code,
            stderr: output.stderr.trim().to_owned(),
        })
    }
}
