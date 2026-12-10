use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn position(calls: &[String], call: &str) -> Result<usize, String> {
    calls
        .iter()
        .position(|made| made == call)
        .ok_or_else(|| format!("no {call} in {calls:?}"))
}

#[tokio::test]
async fn a_stack_pulls_its_images_before_compose_applies_it() -> TestResult {
    let fixture = Fixture::new(false)?;
    let plan = fixture.service.plan(&fixture.selection).await?;
    fixture
        .service
        .apply_reviewed(&fixture.selection, &plan.plan_hash)
        .await?;
    let calls = fixture.runtime.calls()?;
    assert!(
        position(&calls, "pull:app")? < position(&calls, "apply:app")?,
        "{calls:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_stack_pulls_its_images_before_an_old_container_leaves() -> TestResult {
    use mm::app::StackStep;
    let fixture = Fixture::on_node("app-1")?;
    let leaving = Arc::new(RecordingLeaving(Arc::clone(&fixture.runtime)));
    let service = fixture
        .service
        .with_names(Arc::new(WebOnAppTwo))
        .with_node_host(leaving, Arc::new(NoProxy));
    let selection = &fixture.selection;
    on_backend(&fixture.project)?;
    let first = service.plan(selection).await?;
    service.begin_rollout(selection, &first.plan_hash).await?;
    service
        .roll_stack(selection, &first.plan_hash, "app", StackStep::Apply)
        .await?;
    service.finish_rollout(selection, &first.plan_hash).await?;
    write_cluster_project(
        &fixture.project,
        "      web: {stack: app}\n      worker: {stack: app}",
        "services:\n  web: {image: example/web:2}\n  worker: {image: example/worker}\n",
    )?;
    on_backend(&fixture.project)?;
    let second = service.plan(selection).await?;
    service.begin_rollout(selection, &second.plan_hash).await?;
    *fixture.runtime.outdated.lock().map_err(|_| "poisoned")? =
        vec![("web".to_owned(), "web-1-id".to_owned())];
    fixture.runtime.clear()?;
    service
        .roll_stack(selection, &second.plan_hash, "app", StackStep::Apply)
        .await?;
    let calls = fixture.runtime.calls()?;
    let pull = position(&calls, "pull:app")?;
    let leave = calls
        .iter()
        .position(|call| call.starts_with("leave:web-1-id"))
        .ok_or_else(|| format!("web did not leave: {calls:?}"))?;
    assert!(pull < leave, "{calls:?}");
    assert!(pull < position(&calls, "up:app")?, "{calls:?}");
    Ok(())
}

#[derive(Default)]
struct CredentialRecordingJobs {
    credentials: Mutex<Vec<(String, Vec<mm::domain::runtime::RegistryCredential>)>>,
}

#[async_trait]
impl mm::app::ports::DeploymentJobs for CredentialRecordingJobs {
    async fn run(
        &self,
        _selection: &WorkspaceSelection,
        job: &str,
        target: RuntimeTarget,
        plan_hash: &str,
    ) -> Result<mm::domain::scheduler::JobRun, MmError> {
        self.credentials
            .lock()
            .map_err(|_| MmError::State {
                message: "credential recording jobs lock was poisoned".to_owned(),
            })?
            .push((job.to_owned(), target.registry_credentials));
        Ok(mm::domain::scheduler::JobRun {
            id: Uuid::new_v4(),
            project_id: ProjectId(Uuid::parse_str(PROJECT_ID).unwrap_or_else(|_| Uuid::nil())),
            environment: "production".to_owned(),
            job: job.to_owned(),
            schedule: None,
            trigger: mm::domain::scheduler::JobTrigger::BeforeDeploy,
            state: mm::domain::scheduler::JobRunState::Succeeded,
            attempt: 1,
            maximum_attempts: 1,
            fence_token: 1,
            runtime_name: format!("mm-job-{job}"),
            runtime_id: None,
            requested_at_unix_ms: 1,
            scheduled_for_unix_ms: None,
            started_at_unix_ms: Some(1),
            finished_at_unix_ms: Some(2),
            next_attempt_at_unix_ms: None,
            exit_code: Some(0),
            error_code: None,
            output: String::new(),
            output_truncated: false,
            cancellation_requested: false,
            principal: "deploy".to_owned(),
            source: format!("deployment {plan_hash}"),
            node: None,
        })
    }

    async fn sweep(
        &self,
        _selection: &WorkspaceSelection,
        _projects: &[RuntimeTarget],
    ) -> Result<Vec<String>, MmError> {
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn pull_planned_and_roll_job_resolve_staged_registry_credentials() -> TestResult {
    use mm::adapters::secrets::{StagedSlot, StoreChange, StoreStagedChange};
    use mm::domain::runtime::RegistryCredential;
    use zeroize::Zeroizing;

    let fixture = Fixture::on_node("app-1")?;
    let jobs = Arc::new(CredentialRecordingJobs::default());
    let jobs_port: Arc<dyn mm::app::ports::DeploymentJobs> = jobs.clone();
    let service = fixture.service.clone().with_jobs(jobs_port);
    let selection = &fixture.selection;
    write_cluster_project(
        &fixture.project,
        "      web: {stack: app}\n      ops: {stack: app, role: job}",
        "services:\n  web: {image: example/web:1}\n  ops: {image: registry.example.com/shop/ops@sha256:ff0c6cef00000000000000000000000000000000000000000000000000000000}\n",
    )?;
    fs::create_dir_all(fixture.project.join("app"))?;
    fs::write(fixture.project.join("app/.env.example"), "APP_MODE=prod\n")?;
    let config_path = fixture.project.join(".config/mm.yaml");
    let mut config = fs::read_to_string(&config_path)?.replace(
        "  app:\n    path: app\n",
        "  app:\n    path: app\n    env:\n      template: .env.example\n",
    );
    config.push_str(
        "secrets:
  registry_pull_password:
    storage:
      provider: age
      location: registry_pull_password
registries:
  127.0.0.1:5000:
    username: nodes
    password:
      secret: registry_pull_password
  registry.example.com:
    username: nodes
    password:
      secret: registry_pull_password
jobs:
  migrate:
    module: app
    service: ops
    command: [migrate]
    run: before-deploy
",
    );
    fs::write(&config_path, config)?;

    // Stage registry_pull_password as `change: added` (never promoted to active yet).
    fixture.age.initialize()?;
    let reference = SecretReference::new(StorageProviderId::new("age")?, "registry_pull_password")?;
    fixture.age.stage_values(
        Uuid::new_v4(),
        vec![StoreStagedChange {
            slot: StagedSlot::Secret {
                environment: "production".to_owned(),
                reference,
            },
            change: StoreChange::Set {
                revision: Uuid::new_v4().to_string(),
                value: Zeroizing::new("staged-pull-secret-token".to_owned()),
            },
        }],
        "alice",
        1,
    )?;

    let expected = vec![
        RegistryCredential {
            registry: "127.0.0.1:5000".to_owned(),
            username: "nodes".to_owned(),
            password: Zeroizing::new("staged-pull-secret-token".to_owned()),
        },
        RegistryCredential {
            registry: "registry.example.com".to_owned(),
            username: "nodes".to_owned(),
            password: Zeroizing::new("staged-pull-secret-token".to_owned()),
        },
    ];

    let plan = service.plan(selection).await?;
    // Before begin_rollout (RolloutState::Held): Pull / PullStacks resolves staged secret.
    service.pull_planned(selection, &plan, None).await?;
    // After begin_rollout (RolloutState::Running): PullStacks resolves staged secret.
    service.begin_rollout(selection, &plan.plan_hash).await?;
    service
        .pull_planned(selection, &plan, Some(&["app".to_owned()]))
        .await?;
    // Before-deploy job on role: job service also receives staged registry credentials.
    service
        .roll_job(
            selection,
            (&plan.plan_hash, &plan.plan_hash),
            "app",
            "migrate",
        )
        .await?;

    let pulled = fixture
        .runtime
        .pulled_credentials
        .lock()
        .map_err(|_| "poisoned")?
        .clone();
    assert_eq!(
        pulled,
        vec![
            ("app".to_owned(), expected.clone()),
            ("app".to_owned(), expected.clone()),
        ]
    );
    let job_creds = jobs.credentials.lock().map_err(|_| "poisoned")?.clone();
    assert_eq!(job_creds, vec![("migrate".to_owned(), expected)]);
    Ok(())
}
