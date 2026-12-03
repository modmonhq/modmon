use super::*;

use mm::app::StackStep;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const STALE: &str = "DATABASE_PASSWORD=left-by-the-stopped-step\n";

/// A node that finished a first deployment and is in the middle of a
/// second one, whose step ended with `mmd` and left its files.
async fn interrupted_rollout(
    fixture: &Fixture,
) -> Result<(String, String, OperationId), Box<dyn std::error::Error>> {
    write_scaled_project(&fixture.project)?;
    fixture.create_scaled_secret().await?;
    let (service, selection) = (&fixture.service, &fixture.selection);
    let first = service.plan(selection).await?;
    service.begin_rollout(selection, &first.plan_hash).await?;
    service
        .roll_stack(selection, &first.plan_hash, "app", StackStep::Apply)
        .await?;
    service.finish_rollout(selection, &first.plan_hash).await?;

    let compose = fs::read_to_string(fixture.project.join("compose.yaml"))?;
    fs::write(
        fixture.project.join("compose.yaml"),
        compose.replace("example/worker}", "example/worker:2}"),
    )?;
    let second = service.plan(selection).await?;
    assert!(
        second.runtime_secret_plan.is_some(),
        "the step publishes runtime secrets"
    );
    service.begin_rollout(selection, &second.plan_hash).await?;
    service
        .roll_stack(selection, &second.plan_hash, "app", StackStep::Apply)
        .await?;
    let running = StateStore::running_deployments_for_owner(
        fixture.state.as_ref(),
        second.project_id,
        "production",
        fixture.target_id,
    )?;
    let [(operation_id, _)] = running.as_slice() else {
        return Err(format!("one running rollout: {running:?}").into());
    };
    leave_files_of(fixture, *operation_id)?;
    Ok((first.plan_hash, second.plan_hash, *operation_id))
}

fn leave_files_of(fixture: &Fixture, operation_id: OperationId) -> TestResult {
    let id = operation_id.0.to_string();
    let bundle = fixture.environment_directory.join(&id).join("app/app");
    fs::create_dir_all(&bundle)?;
    fs::write(bundle.join("web.env"), STALE)?;
    let staging = fixture
        .environment_directory
        .join(format!(".{id}.{}.tmp", Uuid::new_v4()));
    fs::create_dir_all(&staging)?;
    fs::write(staging.join("web.env"), STALE)?;
    let secrets = fixture.runtime_secret_directory.join(&id);
    fs::create_dir_all(&secrets)?;
    fs::write(secrets.join("app.yaml"), "secrets: {}\n")?;
    Ok(())
}

fn assert_nothing_left(fixture: &Fixture, operation_id: OperationId) -> TestResult {
    let id = operation_id.0.to_string();
    for directory in [
        &fixture.environment_directory,
        &fixture.runtime_secret_directory,
    ] {
        if !directory.exists() {
            continue;
        }
        let left = fs::read_dir(directory)?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<Result<Vec<_>, _>>()?;
        assert!(
            left.iter().all(|name| !name.contains(&id)),
            "{} still holds files of the stopped step: {left:?}",
            directory.display()
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_node_whose_mmd_restarted_mid_step_rolls_back() -> TestResult {
    let fixture = Fixture::on_node("app-1")?;
    let (first, second, operation_id) = interrupted_rollout(&fixture).await?;
    fixture.runtime.clear()?;

    let rolled_back = fixture
        .service
        .rollback_rollout(&fixture.selection, &second, None)
        .await?;

    assert!(rolled_back);
    assert!(
        workload_calls(&fixture)?
            .iter()
            .any(|call| call.starts_with("apply:")),
        "the first deployment's stack is put back: {:?}",
        workload_calls(&fixture)?
    );
    assert_nothing_left(&fixture, operation_id)?;
    let latest = StateStore::latest_successful_deployment_for_owner(
        fixture.state.as_ref(),
        ProjectId(Uuid::parse_str(PROJECT_ID)?),
        "production",
        fixture.target_id,
    )?;
    assert_eq!(latest.map(|plan| plan.plan_hash), Some(first));
    assert!(
        !fixture
            .service
            .rollback_rollout(&fixture.selection, &second, None)
            .await?,
        "the rollout is closed"
    );
    Ok(())
}

#[tokio::test]
async fn the_next_rollout_undoes_one_whose_mmd_restarted_mid_step() -> TestResult {
    let fixture = Fixture::on_node("app-1")?;
    let (_, second, operation_id) = interrupted_rollout(&fixture).await?;
    let compose = fs::read_to_string(fixture.project.join("compose.yaml"))?;
    fs::write(
        fixture.project.join("compose.yaml"),
        compose.replace("example/worker:2}", "example/worker:3}"),
    )?;
    let (service, selection) = (&fixture.service, &fixture.selection);
    let third = service.plan(selection).await?;
    assert_ne!(third.plan_hash, second);

    service.begin_rollout(selection, &third.plan_hash).await?;
    assert_nothing_left(&fixture, operation_id)?;
    service
        .roll_stack(selection, &third.plan_hash, "app", StackStep::Apply)
        .await?;
    service.finish_rollout(selection, &third.plan_hash).await?;
    let latest = StateStore::latest_successful_deployment_for_owner(
        fixture.state.as_ref(),
        third.project_id,
        "production",
        fixture.target_id,
    )?;
    assert_eq!(latest.map(|plan| plan.plan_hash), Some(third.plan_hash));
    assert_nothing_left(&fixture, operation_id)?;
    Ok(())
}

#[test]
fn a_bundle_a_stopped_step_left_is_replaced_and_its_staging_reconciled() -> TestResult {
    use mm::domain::environment::{
        CompiledEnvironmentBundle, CompiledEnvironmentManifest, CompiledServiceEnvironment,
    };
    let temporary = temp_dirs::tempdir()?;
    let run = temporary.path().join("env");
    let store = FilesystemEnvironmentArtifactStore::new(run.clone())?;
    let compiled = CompiledEnvironmentBundle {
        manifest: CompiledEnvironmentManifest {
            project_name: "restart".to_owned(),
            environment: "production".to_owned(),
            input_hash: "input".to_owned(),
            services: Vec::new(),
        },
        services: vec![CompiledServiceEnvironment::new(
            "app".to_owned(),
            "app".to_owned(),
            "web".to_owned(),
            b"TOKEN=current\n".to_vec(),
        )],
    };
    let publish = |operation_id| {
        store.publish(EnvironmentArtifactRequest {
            operation_id,
            delivery_driver: mm::adapters::environment::operation_environment_file_descriptor()?.id,
            bundle: &compiled,
        })
    };
    let (stopped, other) = (OperationId::new(), OperationId::new());
    let left = publish(stopped)?;
    let env_file = left.services[0].path.clone().ok_or("an env file")?;
    fs::write(&env_file, STALE)?;
    for operation_id in [stopped, other] {
        fs::create_dir_all(run.join(format!(".{}.{}.tmp", operation_id.0, Uuid::new_v4())))?;
    }
    assert!(publish(stopped).is_err(), "a publication never overwrites");

    store.reconcile(&HashSet::from([stopped]))?;
    let names = || -> Result<Vec<String>, std::io::Error> {
        fs::read_dir(&run)?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect()
    };
    assert!(
        names()?
            .iter()
            .all(|name| !name.contains(&other.0.to_string())),
        "the staging of an operation that ended goes: {:?}",
        names()?
    );
    store.discard(stopped)?;
    assert!(names()?.is_empty(), "{:?}", names()?);
    let replaced = publish(stopped)?;
    assert_eq!(
        fs::read(replaced.services[0].path.as_ref().ok_or("an env file")?)?,
        b"TOKEN=current\n"
    );
    store.dispose(&replaced)?;
    Ok(())
}
