use super::*;
use crate::domain::build::{IndexedImages, manifest_digest};

impl DockerBuildxBuilder {
    /// The digest to publish for a pushed index, and whether it is an
    /// earlier index with the same images.
    pub(super) async fn keep_identical(
        &self,
        repository: &str,
        built: String,
        tags: &[String],
    ) -> Result<(String, bool), MmError> {
        let pushed = format!("{repository}@{built}");
        let document = self
            .raw_manifest(&pushed)
            .await?
            .ok_or_else(|| MmError::Build {
                message: format!("the registry does not have '{pushed}', which Buildx pushed"),
            })?;
        let Some(images) = IndexedImages::parse(&document).map_err(|message| MmError::Build {
            message: format!("reading '{pushed}': {message}"),
        })?
        else {
            return Ok((built, false));
        };
        let content_tag = images.content_tag();
        if let Some(earlier) = self
            .raw_manifest(&format!("{repository}:{content_tag}"))
            .await?
            && IndexedImages::parse(&earlier).ok().flatten() == Some(images)
        {
            let digest = manifest_digest(&earlier);
            if digest != built {
                self.retag_variant(repository, &digest, repository, tags)
                    .await?;
            }
            return Ok((digest, true));
        }
        self.retag_variant(repository, &built, repository, &[content_tag])
            .await?;
        Ok((built, false))
    }

    async fn raw_manifest(&self, reference: &str) -> Result<Option<String>, MmError> {
        let inspect = docker_command(&self.executable)
            .args(["buildx", "imagetools", "inspect", "--raw"])
            .arg(reference)
            .timeout(Duration::from_secs(2 * 60));
        let output = self.process.run(inspect).await?;
        if output.success() && !output.truncated {
            return Ok(Some(output.stdout.as_str().to_owned()));
        }
        if !output.success() && output.stderr.to_ascii_lowercase().contains("not found") {
            return Ok(None);
        }
        Err(MmError::ProcessFailed {
            program: self.executable.clone(),
            code: output.code,
            stderr: output.stderr.trim().to_owned(),
        })
    }
}
