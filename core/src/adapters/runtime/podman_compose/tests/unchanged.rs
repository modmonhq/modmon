mod unchanged_tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use serde_json::{Value, json};

    use super::{
        LocalDeploymentRuntime, MmError, PodmanComposeRuntime, command_output,
        command_output_with_code, container_host_environment, deployment_target, empty_environment,
        recording_runner,
    };

    const API_IMAGE_ID: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const OLD_IMAGE_ID: &str = "2222222222222222222222222222222222222222222222222222222222222222";
    const WORKER_IMAGE_ID: &str =
        "3333333333333333333333333333333333333333333333333333333333333333";

    struct ContainerFixture<'a> {
        id: &'a str,
        service: &'a str,
        config_hash: &'a str,
        image_id: &'a str,
        running: bool,
        health: Option<&'a str>,
    }

    impl<'a> ContainerFixture<'a> {
        fn healthy(id: &'a str, service: &'a str, config_hash: &'a str, image_id: &'a str) -> Self {
            Self {
                id,
                service,
                config_hash,
                image_id,
                running: true,
                health: Some("healthy"),
            }
        }

        fn inspect_row(&self) -> Value {
            let mut state = json!({ "Running": self.running });
            if let Some(status) = self.health {
                state["Health"] = json!({ "Status": status });
            }
            json!({
                "Id": self.id,
                "Image": self.image_id,
                "State": state,
                "Config": {
                    "Labels": {
                        "com.docker.compose.project": "demo-local-app",
                        "com.docker.compose.service": self.service,
                        "com.docker.compose.config-hash": self.config_hash,
                    }
                }
            })
        }
    }

    fn ps_json(containers: &[ContainerFixture<'_>]) -> String {
        Value::Array(
            containers
                .iter()
                .map(|container| json!({ "Id": container.id }))
                .collect(),
        )
        .to_string()
    }

    fn inspect_json(containers: &[ContainerFixture<'_>]) -> String {
        Value::Array(
            containers
                .iter()
                .map(ContainerFixture::inspect_row)
                .collect(),
        )
        .to_string()
    }

    #[tokio::test]
    async fn reports_unchanged_when_podman_containers_match_hashes_images_counts_and_health()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = PathBuf::from("/workspace");
        let target = deployment_target(&root);
        let containers = [
            ContainerFixture::healthy("c-api", "api", "hash-api", API_IMAGE_ID),
            // Podman reports an empty health status when no healthcheck ran or exists.
            ContainerFixture {
                id: "c-worker",
                service: "worker",
                config_hash: "hash-worker",
                image_id: WORKER_IMAGE_ID,
                running: true,
                health: Some(""),
            },
        ];
        let runner = recording_runner([
            command_output("api hash-api\nworker hash-worker\n"),
            command_output(
                "services:\n  api:\n    image: example.test/api:1.0\n  worker:\n    image: example.test/worker:1.0\n",
            ),
            command_output(&format!("{API_IMAGE_ID}\n{WORKER_IMAGE_ID}\n")),
            command_output(&ps_json(&containers)),
            command_output(&inspect_json(&containers)),
        ]);
        let runtime = PodmanComposeRuntime::with_environment(
            runner.clone(),
            "podman-test",
            empty_environment,
        );

        let unchanged = runtime
            .stack_unchanged(&target, &BTreeMap::new(), &[])
            .await?;

        assert!(unchanged);
        let commands = runner
            .commands
            .lock()
            .map_err(|_| std::io::Error::other("command lock poisoned"))?;
        assert_eq!(commands.len(), 5);
        assert!(commands[0].args.ends_with(&[
            "config".to_owned(),
            "--hash".to_owned(),
            "*".to_owned(),
        ]));
        assert!(commands[1].args.ends_with(&["config".to_owned()]));
        assert!(commands[0].internal_stdout && commands[1].internal_stdout);
        assert_eq!(
            commands[2].args,
            vec![
                "image",
                "inspect",
                "--format",
                "{{.Id}}",
                "example.test/api:1.0",
                "example.test/worker:1.0",
            ]
        );
        assert_eq!(
            commands[3].args,
            vec![
                "ps",
                "--all",
                "--filter",
                "label=com.docker.compose.project=demo-local-app",
                "--format",
                "json",
            ]
        );
        assert_eq!(
            commands[4].args,
            vec![
                "container",
                "inspect",
                "--format",
                "json",
                "c-api",
                "c-worker",
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn reports_changed_when_config_hash_differs() -> Result<(), Box<dyn std::error::Error>> {
        let root = PathBuf::from("/workspace");
        let target = deployment_target(&root);
        let containers = [ContainerFixture::healthy(
            "c-api",
            "api",
            "hash-old",
            API_IMAGE_ID,
        )];
        let runner = recording_runner([
            command_output("api hash-new\n"),
            command_output("services:\n  api:\n    image: example.test/api:1.0\n"),
            command_output(&format!("{API_IMAGE_ID}\n")),
            command_output(&ps_json(&containers)),
            command_output(&inspect_json(&containers)),
        ]);
        let runtime =
            PodmanComposeRuntime::with_environment(runner, "podman-test", empty_environment);

        assert!(
            !runtime
                .stack_unchanged(&target, &BTreeMap::new(), &[])
                .await?
        );
        Ok(())
    }

    #[tokio::test]
    async fn reports_changed_when_image_id_differs_or_image_is_missing_locally()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = PathBuf::from("/workspace");
        let target = deployment_target(&root);

        let containers = [ContainerFixture::healthy(
            "c-api",
            "api",
            "hash-api",
            OLD_IMAGE_ID,
        )];
        let different_image = recording_runner([
            command_output("api hash-api\n"),
            command_output("services:\n  api:\n    image: example.test/api:1.0\n"),
            command_output(&format!("{API_IMAGE_ID}\n")),
            command_output(&ps_json(&containers)),
            command_output(&inspect_json(&containers)),
        ]);
        let runtime = PodmanComposeRuntime::with_environment(
            different_image,
            "podman-test",
            empty_environment,
        );
        assert!(
            !runtime
                .stack_unchanged(&target, &BTreeMap::new(), &[])
                .await?
        );

        let missing_image = recording_runner([
            command_output("api hash-api\n"),
            command_output("services:\n  api:\n    image: example.test/api:1.0\n"),
            command_output_with_code(125, ""),
        ]);
        let runtime = PodmanComposeRuntime::with_environment(
            missing_image.clone(),
            "podman-test",
            empty_environment,
        );
        assert!(
            !runtime
                .stack_unchanged(&target, &BTreeMap::new(), &[])
                .await?
        );
        let commands = missing_image
            .commands
            .lock()
            .map_err(|_| std::io::Error::other("command lock poisoned"))?;
        assert_eq!(
            commands.len(),
            3,
            "missing image stops before listing containers"
        );
        Ok(())
    }

    #[tokio::test]
    async fn ignores_leaving_containers_when_counting_active_containers()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = PathBuf::from("/workspace");
        let target = deployment_target(&root);

        let containers = [
            ContainerFixture::healthy("c-old", "api", "hash-old", OLD_IMAGE_ID),
            ContainerFixture::healthy("c-new", "api", "hash-new", API_IMAGE_ID),
        ];
        let runner = recording_runner([
            command_output("api hash-new\n"),
            command_output("services:\n  api:\n    image: example.test/api:1.0\n"),
            command_output(&format!("{API_IMAGE_ID}\n")),
            command_output(&ps_json(&containers)),
            command_output(&inspect_json(&containers)),
        ]);
        let runtime =
            PodmanComposeRuntime::with_environment(runner, "podman-test", empty_environment);
        assert!(
            runtime
                .stack_unchanged(&target, &BTreeMap::new(), &["c-old".to_owned()])
                .await?
        );

        // If the only matching container is itself leaving, nothing active remains.
        let only_leaving = [ContainerFixture::healthy(
            "c-new",
            "api",
            "hash-new",
            API_IMAGE_ID,
        )];
        let runner = recording_runner([
            command_output("api hash-new\n"),
            command_output("services:\n  api:\n    image: example.test/api:1.0\n"),
            command_output(&format!("{API_IMAGE_ID}\n")),
            command_output(&ps_json(&only_leaving)),
            command_output(&inspect_json(&only_leaving)),
        ]);
        let runtime =
            PodmanComposeRuntime::with_environment(runner, "podman-test", empty_environment);
        assert!(
            !runtime
                .stack_unchanged(&target, &BTreeMap::new(), &["c-new".to_owned()])
                .await?
        );
        Ok(())
    }

    #[tokio::test]
    async fn reports_changed_when_pull_policy_is_always() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = PathBuf::from("/workspace");
        let target = deployment_target(&root);
        let containers = [ContainerFixture::healthy(
            "c-api",
            "api",
            "hash-api",
            API_IMAGE_ID,
        )];
        let runner = recording_runner([
            command_output("api hash-api\n"),
            command_output(
                "services:\n  api:\n    image: example.test/api:1.0\n    pull_policy: always\n",
            ),
            command_output(&format!("{API_IMAGE_ID}\n")),
            command_output(&ps_json(&containers)),
            command_output(&inspect_json(&containers)),
        ]);
        let runtime =
            PodmanComposeRuntime::with_environment(runner, "podman-test", empty_environment);

        assert!(
            !runtime
                .stack_unchanged(&target, &BTreeMap::new(), &[])
                .await?
        );
        Ok(())
    }

    #[tokio::test]
    async fn reports_changed_on_count_mismatch_or_unhealthy_or_stopped_container()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = PathBuf::from("/workspace");
        let target = deployment_target(&root);
        let two_wanted = BTreeMap::from([("api".to_owned(), 2_u32)]);

        // Wants 2 containers, only 1 runs.
        let one = [ContainerFixture::healthy(
            "c-1",
            "api",
            "hash-api",
            API_IMAGE_ID,
        )];
        let runner = recording_runner([
            command_output("api hash-api\n"),
            command_output("services:\n  api:\n    image: example.test/api:1.0\n"),
            command_output(&format!("{API_IMAGE_ID}\n")),
            command_output(&ps_json(&one)),
            command_output(&inspect_json(&one)),
        ]);
        let runtime =
            PodmanComposeRuntime::with_environment(runner, "podman-test", empty_environment);
        assert!(!runtime.stack_unchanged(&target, &two_wanted, &[]).await?);

        // Wants 2 containers, 2 healthy containers run.
        let two = [
            ContainerFixture::healthy("c-1", "api", "hash-api", API_IMAGE_ID),
            ContainerFixture::healthy("c-2", "api", "hash-api", API_IMAGE_ID),
        ];
        let runner = recording_runner([
            command_output("api hash-api\n"),
            command_output("services:\n  api:\n    image: example.test/api:1.0\n"),
            command_output(&format!("{API_IMAGE_ID}\n")),
            command_output(&ps_json(&two)),
            command_output(&inspect_json(&two)),
        ]);
        let runtime =
            PodmanComposeRuntime::with_environment(runner, "podman-test", empty_environment);
        assert!(runtime.stack_unchanged(&target, &two_wanted, &[]).await?);

        // Unhealthy container.
        let unhealthy = [ContainerFixture {
            id: "c-1",
            service: "api",
            config_hash: "hash-api",
            image_id: API_IMAGE_ID,
            running: true,
            health: Some("unhealthy"),
        }];
        let runner = recording_runner([
            command_output("api hash-api\n"),
            command_output("services:\n  api:\n    image: example.test/api:1.0\n"),
            command_output(&format!("{API_IMAGE_ID}\n")),
            command_output(&ps_json(&unhealthy)),
            command_output(&inspect_json(&unhealthy)),
        ]);
        let runtime =
            PodmanComposeRuntime::with_environment(runner, "podman-test", empty_environment);
        assert!(
            !runtime
                .stack_unchanged(&target, &BTreeMap::new(), &[])
                .await?
        );

        // Stopped container.
        let stopped = [ContainerFixture {
            id: "c-1",
            service: "api",
            config_hash: "hash-api",
            image_id: API_IMAGE_ID,
            running: false,
            health: Some("healthy"),
        }];
        let runner = recording_runner([
            command_output("api hash-api\n"),
            command_output("services:\n  api:\n    image: example.test/api:1.0\n"),
            command_output(&format!("{API_IMAGE_ID}\n")),
            command_output(&ps_json(&stopped)),
            command_output(&inspect_json(&stopped)),
        ]);
        let runtime =
            PodmanComposeRuntime::with_environment(runner, "podman-test", empty_environment);
        assert!(
            !runtime
                .stack_unchanged(&target, &BTreeMap::new(), &[])
                .await?
        );
        Ok(())
    }

    #[tokio::test]
    async fn rejects_redirected_engine_environment_before_running_podman()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = PathBuf::from("/workspace");
        let target = deployment_target(&root);
        let runner = recording_runner(Vec::new());
        let runtime = PodmanComposeRuntime::with_environment(
            runner.clone(),
            "podman-test",
            container_host_environment,
        );

        let result = runtime
            .stack_unchanged(&target, &BTreeMap::new(), &[])
            .await;

        assert!(matches!(result, Err(MmError::Security { .. })));
        let commands = runner
            .commands
            .lock()
            .map_err(|_| std::io::Error::other("command lock poisoned"))?;
        assert!(commands.is_empty());
        Ok(())
    }
}
