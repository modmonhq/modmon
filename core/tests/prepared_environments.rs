//! The steps of one rollout on a node share the environment the first of
//! them compiled; a node keeps a few rollouts' environments at most, and
//! forgets one when its rollout ends.

use std::sync::Arc;

use mm::app::{EnvironmentMaterial, PreparedEnvironments};
use mm::domain::operation::OperationId;
use uuid::Uuid;

fn material() -> Arc<EnvironmentMaterial> {
    Arc::new(EnvironmentMaterial {
        compiled: None,
        registry_credentials: Vec::new(),
    })
}

fn operation(number: u128) -> OperationId {
    OperationId(Uuid::from_u128(number))
}

#[test]
fn every_step_of_a_rollout_gets_the_environment_its_first_step_kept() {
    let prepared = PreparedEnvironments::default();
    assert!(prepared.get(operation(1)).is_none());
    let kept = material();
    prepared.keep(operation(1), Arc::clone(&kept));
    for _ in 0..3 {
        let again = prepared.get(operation(1));
        assert!(again.is_some_and(|again| Arc::ptr_eq(&again, &kept)));
    }
    assert!(prepared.get(operation(2)).is_none());
    assert!(prepared.holds(operation(1)));

    prepared.forget(operation(1));
    assert!(prepared.get(operation(1)).is_none());
    assert!(prepared.is_empty());
}

#[test]
fn a_node_keeps_four_rollouts_and_lets_the_least_recently_used_go() {
    let prepared = PreparedEnvironments::default();
    for number in 1..=4 {
        prepared.keep(operation(number), material());
    }
    assert!(prepared.get(operation(1)).is_some());
    prepared.keep(operation(5), material());
    assert_eq!(prepared.len(), 4);
    assert!(prepared.holds(operation(1)), "used last, so kept");
    assert!(
        !prepared.holds(operation(2)),
        "the least recently used goes"
    );
    for number in [3, 4, 5] {
        assert!(prepared.holds(operation(number)));
    }

    prepared.keep(operation(3), material());
    assert_eq!(prepared.len(), 4, "keeping one again replaces it");
}

#[test]
fn concurrent_rollout_steps_publish_and_dispose_independent_artifact_dirs()
-> Result<(), Box<dyn std::error::Error>> {
    use mm::adapters::environment::FilesystemEnvironmentArtifactStore;
    use mm::app::ports::{EnvironmentArtifactRequest, EnvironmentArtifactStore};
    use mm::domain::environment::{
        CompiledEnvironmentBundle, CompiledEnvironmentManifest, CompiledServiceEnvironment,
        CompiledServiceManifest,
    };
    use mm::domain::secret_contract::DeliveryDriverId;

    let temp = tempfile::tempdir()?;
    let store = FilesystemEnvironmentArtifactStore::new(temp.path().to_path_buf())?;
    let compiled = CompiledEnvironmentBundle {
        manifest: CompiledEnvironmentManifest {
            project_name: "demo".to_owned(),
            environment: "staging".to_owned(),
            input_hash: "abc".to_owned(),
            services: vec![CompiledServiceManifest {
                module: "web".to_owned(),
                stack: "api".to_owned(),
                service: "web".to_owned(),
                variable_count: 1,
                secret_count: 0,
            }],
        },
        services: vec![CompiledServiceEnvironment::new(
            "web".to_owned(),
            "api".to_owned(),
            "web".to_owned(),
            b"APP_MODE=prod\n".to_vec(),
        )],
    };

    let step_a = OperationId::new();
    let step_b = OperationId::new();
    let driver = DeliveryDriverId::from_static("operation-env-file");
    let bundle_a = store.publish(EnvironmentArtifactRequest {
        operation_id: step_a,
        delivery_driver: driver.clone(),
        bundle: &compiled,
    })?;
    let bundle_b = store.publish(EnvironmentArtifactRequest {
        operation_id: step_b,
        delivery_driver: driver,
        bundle: &compiled,
    })?;

    assert_ne!(bundle_a.root, bundle_b.root);
    assert!(bundle_a.root.exists());
    assert!(bundle_b.root.exists());

    store.dispose(&bundle_a)?;
    assert!(!bundle_a.root.exists());
    assert!(
        bundle_b.root.exists(),
        "disposing step A must not remove step B's artifact directory"
    );

    store.dispose(&bundle_b)?;
    assert!(!bundle_b.root.exists());
    Ok(())
}
