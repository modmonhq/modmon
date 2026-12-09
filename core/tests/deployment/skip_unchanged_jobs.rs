use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct RecordingJobs {
    ran: Mutex<Vec<String>>,
}

#[async_trait]
impl mm::app::ports::DeploymentJobs for RecordingJobs {
    async fn run(
        &self,
        _selection: &WorkspaceSelection,
        job: &str,
        _target: RuntimeTarget,
        plan_hash: &str,
    ) -> Result<mm::domain::scheduler::JobRun, MmError> {
        self.ran
            .lock()
            .map_err(|_| MmError::State {
                message: "recording jobs lock was poisoned".to_owned(),
            })?
            .push(job.to_owned());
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
async fn before_deploy_job_skips_only_when_opted_in_and_stack_is_unchanged() -> TestResult {
    use mm::app::JobStepOutcome;

    let fixture = Fixture::on_node("app-1")?;
    let jobs = Arc::new(RecordingJobs::default());
    let jobs_port: Arc<dyn mm::app::ports::DeploymentJobs> = jobs.clone();
    let service = fixture.service.clone().with_jobs(jobs_port);
    let selection = &fixture.selection;
    write_cluster_project(
        &fixture.project,
        "      web: {stack: app}",
        "services:\n  web: {image: example/web:1}\n",
    )?;
    let config_path = fixture.project.join(".config/mm.yaml");
    let mut config = fs::read_to_string(&config_path)?;
    config.push_str(
        "jobs:
  always-run:
    module: app
    service: web
    command: [always]
    run: before-deploy
  migrate:
    module: app
    service: web
    command: [migrate]
    run: before-deploy
    skip-when-unchanged: true
",
    );
    fs::write(&config_path, config)?;
    let plan = service.plan(selection).await?;
    service.begin_rollout(selection, &plan.plan_hash).await?;

    // When the stack is unchanged: opted-in job skips, default job still runs.
    fixture
        .runtime
        .report_unchanged
        .store(true, Ordering::SeqCst);
    let skipped = service
        .roll_job(
            selection,
            (&plan.plan_hash, &plan.plan_hash),
            "app",
            "migrate",
        )
        .await?;
    assert_eq!(skipped, JobStepOutcome::Skipped);
    let ran_always = service
        .roll_job(
            selection,
            (&plan.plan_hash, &plan.plan_hash),
            "app",
            "always-run",
        )
        .await?;
    assert!(matches!(ran_always, JobStepOutcome::Ran(_)));
    assert_eq!(
        *jobs.ran.lock().map_err(|_| "poisoned")?,
        vec!["always-run".to_owned()]
    );

    // When the stack changed: opted-in job runs.
    fixture
        .runtime
        .report_unchanged
        .store(false, Ordering::SeqCst);
    let ran_migrate = service
        .roll_job(
            selection,
            (&plan.plan_hash, &plan.plan_hash),
            "app",
            "migrate",
        )
        .await?;
    assert!(matches!(ran_migrate, JobStepOutcome::Ran(_)));
    assert_eq!(
        *jobs.ran.lock().map_err(|_| "poisoned")?,
        vec!["always-run".to_owned(), "migrate".to_owned()]
    );
    Ok(())
}
