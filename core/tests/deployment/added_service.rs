use super::*;

use mm::app::{StackOutcome, StackStep};
use mm::domain::rollout::RolloutChanges;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const SECRET_FILE: &str =
    "        secret-files:\n          database-password:\n            secret: database.password\n";

/// Adds `service` to module `app` of the fixture's project with `entry`
/// under it, and makes `compose` the stack's file.
fn add_service(project: &Path, service: &str, entry: &str, compose: &str) -> TestResult {
    let path = project.join(".config/mm.yaml");
    let config = fs::read_to_string(&path)?;
    assert_eq!(config.matches("    services:\n").count(), 1, "{config}");
    fs::write(
        &path,
        config.replacen(
            "    services:\n",
            &format!("    services:\n      {service}:\n        stack: app\n{entry}"),
            1,
        ),
    )?;
    fs::write(project.join("compose.yaml"), compose)?;
    Ok(())
}

fn finished(fixture: &Fixture) -> Result<Option<String>, Box<dyn std::error::Error>> {
    Ok(StateStore::latest_successful_deployment_for_owner(
        fixture.state.as_ref(),
        ProjectId(Uuid::parse_str(PROJECT_ID)?),
        "production",
        fixture.target_id,
    )?
    .map(|plan| plan.plan_hash))
}

/// A node that finished a first deployment of the scaled project.
async fn deployed_node() -> Result<(Fixture, String), Box<dyn std::error::Error>> {
    let fixture = Fixture::on_node("app-1")?;
    write_scaled_project(&fixture.project)?;
    fixture.create_scaled_secret().await?;
    let (service, selection) = (&fixture.service, &fixture.selection);
    let first = service.plan(selection).await?;
    service.begin_rollout(selection, &first.plan_hash).await?;
    service
        .roll_stack(selection, &first.plan_hash, "app", StackStep::Apply)
        .await?;
    service.finish_rollout(selection, &first.plan_hash).await?;
    Ok((fixture, first.plan_hash))
}

#[tokio::test]
async fn a_rollback_removes_a_service_the_failed_deployment_added_and_puts_the_rest_back()
-> TestResult {
    for docker in [true, false] {
        let fixture = Fixture::new(false)?;
        if docker {
            fixture.configure_runtime_secret().await?;
        }
        let path = fixture.project.join(".config/mm.yaml");
        let config = fs::read_to_string(&path)?;
        assert_eq!(config.matches("      domain: app\n").count(), 1, "{config}");
        fs::write(
            &path,
            config.replace(
                "      domain: app\n",
                "      domain: app\n      service: web\n",
            ),
        )?;
        let (service, selection) = (&fixture.service, &fixture.selection);
        let first = service.plan(selection).await?;
        service.apply_reviewed(selection, &first.plan_hash).await?;
        add_service(
            &fixture.project,
            "controller",
            if docker { SECRET_FILE } else { "" },
            "services:\n  web:\n    image: example/web\n    expose: [8080]\n  controller: {image: example/controller}\n",
        )?;
        let second = service.plan(selection).await?;
        fixture.runtime.clear()?;
        fixture
            .runtime
            .fail_convergence
            .store(true, Ordering::SeqCst);

        let error = service
            .apply_reviewed(selection, &second.plan_hash)
            .await
            .err()
            .ok_or("an unhealthy deployment succeeded")?;

        assert!(
            !matches!(error, MmError::OperationFailure { .. }),
            "the rollback failed ({docker}): {error}"
        );
        assert_eq!(
            error.step_failure().map(|failure| failure.reason.as_str()),
            Some("injected convergence failure")
        );
        let calls = workload_calls(&fixture)?;
        let restored = calls
            .iter()
            .rposition(|call| call == "apply:app")
            .ok_or("the stack was not put back")?;
        assert_eq!(
            calls[restored + 1..],
            ["stop:app:controller"],
            "the added service goes once the stack runs its previous files ({docker}): {calls:?}"
        );
        assert_eq!(
            fixture
                .state
                .latest_successful_deployment_for_owner(
                    first.project_id,
                    "local",
                    fixture.target_id
                )?
                .map(|plan| plan.plan_hash),
            Some(first.plan_hash.clone())
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_node_rollback_removes_a_service_the_failed_step_added() -> TestResult {
    let (fixture, first) = deployed_node().await?;
    let (service, selection) = (&fixture.service, &fixture.selection);
    let compose = "services:\n  web: {image: example/web, depends_on: [worker]}\n  worker: {image: example/worker}\n  controller: {image: example/controller}\n  seed: {image: example/seed}\n";
    add_service(
        &fixture.project,
        "controller",
        &format!("        placement: all\n{SECRET_FILE}"),
        compose,
    )?;
    add_service(
        &fixture.project,
        "seed",
        "        placement: all\n        role: job\n",
        compose,
    )?;
    let second = service.plan(selection).await?;
    assert!(
        (second.stacks[0].artifact.manifest.services.iter())
            .any(|known| known.service == "seed" && known.is_job_only()),
        "the plan has a job service of its own"
    );
    service.begin_rollout(selection, &second.plan_hash).await?;
    fixture
        .runtime
        .fail_convergence
        .store(true, Ordering::SeqCst);
    let failed = service
        .roll_stack(selection, &second.plan_hash, "app", StackStep::Apply)
        .await?;
    assert!(matches!(failed, StackOutcome::Failed(_)), "{failed:?}");
    assert!(fixture.runtime.runs()?.contains(&"controller".to_owned()));
    fixture.runtime.clear()?;

    let mut changes = RolloutChanges::default();
    changes.note("app", false);
    assert!(
        service
            .rollback_rollout(selection, &second.plan_hash, Some(&changes))
            .await?
    );

    assert_eq!(
        workload_calls(&fixture)?,
        ["apply:app", "stop:app:controller"]
    );
    let runs = fixture.runtime.runs()?;
    assert!(!runs.contains(&"controller".to_owned()), "{runs:?}");
    assert!(
        ["web", "worker"]
            .iter()
            .all(|kept| runs.contains(&(*kept).to_owned())),
        "{runs:?}"
    );
    let calls = fixture.runtime.scaled_calls()?;
    let restored = calls.last().ok_or("the stack was not put back")?;
    assert_eq!(restored.call, "apply");
    assert_eq!(
        restored.counts,
        BTreeMap::from([("web".to_owned(), 2), ("worker".to_owned(), 2)])
    );
    assert!(
        restored
            .files
            .iter()
            .any(|text| text.contains("database-password")),
        "web keeps its secret file: {:?}",
        restored.files
    );
    assert_eq!(finished(&fixture)?, Some(first));
    assert!(
        !service
            .rollback_rollout(selection, &second.plan_hash, None)
            .await?,
        "the rollout is closed"
    );
    Ok(())
}

#[tokio::test]
async fn an_ahead_rollback_removes_a_service_the_failed_step_added() -> TestResult {
    let (fixture, first) = deployed_node().await?;
    let (service, selection) = (&fixture.service, &fixture.selection);
    add_service(
        &fixture.project,
        "broker",
        &format!("        placement: all\n{SECRET_FILE}"),
        "services:\n  web: {image: example/web, depends_on: [worker, broker]}\n  worker: {image: example/worker:2}\n  broker: {image: example/broker}\n",
    )?;
    let second = service.plan(selection).await?;
    assert_eq!(
        second
            .rollout
            .ahead
            .iter()
            .map(|placed| placed.service.as_str())
            .collect::<Vec<_>>(),
        ["broker", "worker"]
    );
    service.begin_rollout(selection, &second.plan_hash).await?;
    service
        .roll_stack(selection, &second.plan_hash, "app", StackStep::Ahead)
        .await?;
    fixture.runtime.clear()?;

    let mut changes = RolloutChanges::default();
    changes.note("app", true);
    assert!(
        service
            .rollback_rollout(selection, &second.plan_hash, Some(&changes))
            .await?
    );

    let calls = fixture
        .runtime
        .calls()?
        .into_iter()
        .filter(|call| {
            ["ahead:", "apply:", "up:", "stop:"]
                .iter()
                .any(|prefix| call.starts_with(prefix))
        })
        .collect::<Vec<_>>();
    assert_eq!(calls, ["ahead:app:worker", "stop:app:broker"]);
    assert_eq!(finished(&fixture)?, Some(first));
    Ok(())
}
