use super::*;
use crate::domain::build::{IndexedImages, manifest_digest};

struct PublishProcess {
    build: MaterializingBuildProcess,
    registry: QueueProcess,
}

#[async_trait]
impl ProcessRunner for PublishProcess {
    async fn run(&self, specification: CommandSpec) -> Result<CommandOutput, MmError> {
        if specification.arguments().nth(1) == Some("build") {
            self.build.run(specification).await
        } else {
            self.registry.run(specification).await
        }
    }
}

fn index(image: &str, attestation: &str) -> String {
    serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [
            {
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "digest": image,
                "size": 551,
                "platform": {"architecture": "amd64", "os": "linux"},
            },
            {
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "digest": attestation,
                "size": 840,
                "annotations": {
                    "vnd.docker.reference.digest": image,
                    "vnd.docker.reference.type": "attestation-manifest",
                },
                "platform": {"architecture": "unknown", "os": "unknown"},
            },
        ],
    })
    .to_string()
}

fn content_tag(document: &str) -> Result<String, Box<dyn std::error::Error>> {
    Ok(IndexedImages::parse(document)?
        .ok_or("index without images")?
        .content_tag())
}

fn found(document: &str) -> CommandOutput {
    queued_output(0, document, "")
}

fn verified(digest: &str) -> CommandOutput {
    queued_output(0, &format!(r#"{{"digest":"{digest}"}}"#), "")
}

struct Published {
    result: Result<BuiltImage, MmError>,
    commands: Vec<String>,
}

async fn publish(
    built: &str,
    registry: Vec<CommandOutput>,
) -> Result<Published, Box<dyn std::error::Error>> {
    let project = crate::test_support::tempdir()?;
    fs::create_dir(project.path().join("app"))?;
    fs::write(project.path().join("app/Dockerfile"), "FROM scratch\n")?;
    let artifacts = crate::test_support::tempdir()?;
    let process = Arc::new(PublishProcess {
        build: MaterializingBuildProcess {
            digest: built.to_owned(),
        },
        registry: QueueProcess {
            outputs: Mutex::new(registry.into()),
            commands: Mutex::new(Vec::new()),
        },
    });
    let builder = DockerBuildxBuilder::new(process.clone(), artifacts.path().join("builds"));
    let operation_id = crate::domain::operation::OperationId::new();
    let guard = builder.begin_operation(operation_id)?;
    let unit = live_unit(project.path(), "app", "example.test/app")?;
    let variant = ImageBuildVariantPlan {
        target: None,
        tag_suffix: String::new(),
        tags: vec!["published".to_owned()],
        stage: None,
        args: BTreeMap::new(),
    };
    let result = builder
        .build_variant(BuildVariantRequest {
            operation_id,
            project_root: project.path(),
            plan_hash: &"2".repeat(64),
            platforms: &["linux/amd64".to_owned()],
            publish: true,
            unit: &unit,
            variant: &variant,
            secrets: &BTreeMap::new(),
            dependencies: &[],
            upstream_contexts: &[],
            engine: None,
        })
        .await;
    drop(guard);
    let commands = process
        .registry
        .commands
        .lock()
        .map_err(|_| "command lock")?
        .clone();
    Ok(Published { result, commands })
}

fn inspect(reference: &str) -> String {
    format!("docker buildx imagetools inspect --raw {reference}")
}

fn retag(tag: &str, digest: &str) -> [String; 2] {
    [
        format!(
            "docker buildx imagetools create --tag example.test/app:{tag} example.test/app@{digest}"
        ),
        format!("docker buildx imagetools inspect --format {{{{json .}}}} example.test/app:{tag}"),
    ]
}

#[tokio::test]
async fn an_unchanged_image_keeps_the_digest_of_its_earlier_index()
-> Result<(), Box<dyn std::error::Error>> {
    let built = digest('9');
    let pushed = index(&digest('a'), &digest('1'));
    let earlier = index(&digest('a'), &digest('2'));
    let earlier_digest = manifest_digest(&earlier);
    let tag = content_tag(&pushed)?;
    let outcome = publish(
        &built,
        vec![
            found(&pushed),
            found(&earlier),
            queued_output(0, "", ""),
            verified(&earlier_digest),
        ],
    )
    .await?;
    let image = outcome.result?;
    assert_eq!(image.digest, earlier_digest);
    assert!(image.reused);
    assert!(image.archive.is_none());
    assert_eq!(image.tags, ["example.test/app:published"]);
    let mut expected = vec![
        inspect(&format!("example.test/app@{built}")),
        inspect(&format!("example.test/app:{tag}")),
    ];
    expected.extend(retag("published", &earlier_digest));
    assert_eq!(outcome.commands, expected);

    let reproduced = manifest_digest(&pushed);
    let outcome = publish(&reproduced, vec![found(&pushed), found(&pushed)]).await?;
    let image = outcome.result?;
    assert_eq!(image.digest, reproduced);
    assert!(image.reused);
    assert_eq!(outcome.commands.len(), 2);
    Ok(())
}

#[tokio::test]
async fn a_new_image_is_published_under_its_content_tag() -> Result<(), Box<dyn std::error::Error>>
{
    let built = digest('9');
    let pushed = index(&digest('a'), &digest('1'));
    let tag = content_tag(&pushed)?;
    let missing = queued_output(
        1,
        "",
        &format!("ERROR: example.test/app:{tag}: not found\n"),
    );
    let different = found(&index(&digest('b'), &digest('2')));
    for earlier in [missing, different] {
        let outcome = publish(
            &built,
            vec![
                found(&pushed),
                earlier,
                queued_output(0, "", ""),
                verified(&built),
            ],
        )
        .await?;
        let image = outcome.result?;
        assert_eq!(image.digest, built);
        assert!(!image.reused);
        let mut expected = vec![
            inspect(&format!("example.test/app@{built}")),
            inspect(&format!("example.test/app:{tag}")),
        ];
        expected.extend(retag(&tag, &built));
        assert_eq!(outcome.commands, expected);
    }
    Ok(())
}

#[tokio::test]
async fn a_registry_failure_while_comparing_images_fails_the_publish()
-> Result<(), Box<dyn std::error::Error>> {
    let built = digest('9');
    let pushed = index(&digest('a'), &digest('1'));
    let outcome = publish(
        &built,
        vec![
            found(&pushed),
            queued_output(1, "", "ERROR: unauthorized: authentication required\n"),
        ],
    )
    .await?;
    assert!(matches!(
        outcome.result,
        Err(MmError::ProcessFailed { ref stderr, .. }) if stderr == "ERROR: unauthorized: authentication required"
    ));

    let outcome = publish(
        &built,
        vec![queued_output(1, "", "ERROR: example.test/app: not found\n")],
    )
    .await?;
    assert!(matches!(outcome.result, Err(MmError::Build { .. })));
    let outcome = publish(&built, vec![found("not json")]).await?;
    assert!(matches!(outcome.result, Err(MmError::Build { .. })));
    Ok(())
}

#[tokio::test]
async fn a_single_manifest_is_published_as_built() -> Result<(), Box<dyn std::error::Error>> {
    let built = digest('9');
    let manifest = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "layers": [],
    })
    .to_string();
    let outcome = publish(&built, vec![found(&manifest)]).await?;
    let image = outcome.result?;
    assert_eq!(image.digest, built);
    assert!(!image.reused);
    assert_eq!(
        outcome.commands,
        [inspect(&format!("example.test/app@{built}"))]
    );
    Ok(())
}
