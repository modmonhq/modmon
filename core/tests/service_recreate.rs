//! `mm service recreate` on the host: the runtime replaces every container
//! of the named service with a new one from the stack's files and starts
//! none of what it depends on. Docker Compose does it with
//! `up --force-recreate --no-deps`; podman-compose recreates what a named
//! service depends on with `--force-recreate`, so on Podman mm removes the
//! service's containers itself and has Compose start new ones. Volumes are
//! never removed.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use mm::adapters::runtime::{DockerComposeRuntime, PodmanComposeRuntime};
use mm::app::ports::{CommandOutput, CommandSpec, LocalDeploymentRuntime, ProcessRunner};
use mm::domain::error::MmError;
use mm::domain::runtime::RuntimeTarget;
use mm::domain::target::{NamedTarget, TargetDefinition, TargetId};
use mm::domain::workspace::ProjectId;
use uuid::Uuid;
use zeroize::Zeroizing;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Answers every command, and lists one container of `web` when asked for
/// that service's containers.
#[derive(Default)]
struct Engine {
    commands: Mutex<Vec<Vec<String>>>,
}

impl Engine {
    fn commands(&self) -> Vec<Vec<String>> {
        self.commands
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[async_trait::async_trait]
impl ProcessRunner for Engine {
    async fn run(&self, specification: CommandSpec) -> Result<CommandOutput, MmError> {
        let arguments = specification.redacted_record().arguments;
        let lists_web = arguments.first().map(String::as_str) == Some("ps")
            && arguments
                .iter()
                .any(|argument| argument == "label=com.docker.compose.service=web");
        self.commands
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(arguments);
        Ok(CommandOutput {
            code: Some(0),
            stdout: Zeroizing::new(if lists_web {
                r#"[{"Id":"web-old-1"}]"#.to_owned()
            } else {
                String::new()
            }),
            stderr: Zeroizing::new(String::new()),
            truncated: false,
        })
    }
}

fn target() -> RuntimeTarget {
    let root = PathBuf::from("/srv/shop");
    RuntimeTarget {
        root: root.clone(),
        project_directory: root.clone(),
        target: Some(NamedTarget::new(
            "local".to_owned(),
            TargetDefinition::local(TargetId(Uuid::from_u128(7))),
        )),
        project_id: ProjectId(Uuid::from_u128(8)),
        environment: "production".to_owned(),
        stack_name: "app".to_owned(),
        project_name: "shop".to_owned(),
        artifact_hash: "fixture-hash".to_owned(),
        compose_files: vec![root.join("compose.yaml")],
        user_compose_file_count: 1,
        interpolation_environment: Default::default(),
        installation_scoped: false,
        registry_credentials: Vec::new(),
    }
}

fn the_up(commands: &[Vec<String>]) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let ups = commands
        .iter()
        .filter(|command| command.iter().any(|argument| argument == "up"))
        .collect::<Vec<_>>();
    match ups.as_slice() {
        [up] => {
            let at = up
                .iter()
                .position(|argument| argument == "up")
                .ok_or("no up")?;
            Ok(up[at..].to_vec())
        }
        _ => Err(format!("expected one compose up, got {ups:?}").into()),
    }
}

#[tokio::test]
async fn docker_compose_recreates_the_service_alone_with_force_recreate() -> TestResult {
    let engine = Arc::new(Engine::default());
    DockerComposeRuntime::new(engine.clone())
        .recreate_services(
            &target(),
            &["web".to_owned()],
            &BTreeMap::from([("web".to_owned(), 2)]),
        )
        .await?;
    let commands = engine.commands();
    assert_eq!(
        the_up(&commands)?,
        [
            "up",
            "-d",
            "--force-recreate",
            "--scale",
            "web=2",
            "--no-build",
            "--no-deps",
            "web"
        ]
    );
    assert!(
        !commands
            .iter()
            .flatten()
            .any(|argument| argument == "--remove-orphans"
                || argument == "-v"
                || argument == "--volumes"),
        "{commands:?}"
    );
    Ok(())
}

#[tokio::test]
async fn podman_removes_the_service_containers_then_starts_new_ones_alone() -> TestResult {
    let engine = Arc::new(Engine::default());
    PodmanComposeRuntime::with_executable(engine.clone(), "podman")
        .recreate_services(&target(), &["web".to_owned()], &BTreeMap::new())
        .await?;
    let commands = engine.commands();
    let position = |wanted: &[&str]| {
        commands.iter().position(|command| {
            command
                .iter()
                .map(String::as_str)
                .eq(wanted.iter().copied())
        })
    };
    let stop = position(&["stop", "web-old-1"]).ok_or("the old container was not stopped")?;
    let remove =
        position(&["rm", "--force", "web-old-1"]).ok_or("the old container was not removed")?;
    let up = commands
        .iter()
        .position(|command| command.iter().any(|argument| argument == "up"))
        .ok_or("compose up did not run")?;
    assert!(stop < remove && remove < up, "{commands:?}");
    assert_eq!(
        the_up(&commands)?,
        ["up", "-d", "--no-build", "--no-deps", "web"]
    );
    assert!(
        !commands
            .iter()
            .flatten()
            .any(|argument| argument == "volume"
                || argument == "--volumes"
                || argument == "--force-recreate"),
        "{commands:?}"
    );
    Ok(())
}
