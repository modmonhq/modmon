//! What `mmd` says about its host's container engine when a client asks
//! about the node (`mm target nodes`, `mm doctor`).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::domain::remote::EngineFacts;
use crate::domain::runtime::RuntimeKind;

/// How long a probe of the engine is kept: a node is asked about itself
/// often (the terminal UI, `mm target nodes`), and the engine's version
/// and Compose provider change only with packages.
const KEEP: Duration = Duration::from_secs(60);
/// How long a node waits for its engine to answer before it says so.
const PATIENCE: Duration = Duration::from_secs(5);

/// The last probe of the host's engine.
#[derive(Default)]
pub(crate) struct HostEngine {
    last: Mutex<Option<(Instant, EngineFacts)>>,
}

/// Whether the host's Docker Engine mounts a bind recursively read-only
/// when asked, by what its API says about itself; `false` when it does not
/// answer in time.
async fn recursive_read_only(runtime: RuntimeKind) -> bool {
    let Some(api) = super::engine_api::host_api(runtime) else {
        return false;
    };
    let asked = crate::adapters::runtime::engine_containers::engine_versions(&api);
    matches!(
        tokio::time::timeout(PATIENCE, asked).await,
        Ok(Ok((api, kernel))) if crate::domain::remote::recursive_read_only(&api, &kernel)
    )
}

/// The host's containers whose AppArmor profile the kernel has not loaded;
/// none when the engine does not answer in time.
async fn unloaded_profiles(runtime: RuntimeKind) -> Vec<crate::domain::remote::ContainerProfile> {
    let Ok(engine) = super::RuntimeComposition::new().factory.deployment(runtime) else {
        return Vec::new();
    };
    match tokio::time::timeout(PATIENCE, engine.unloaded_apparmor()).await {
        Ok(Ok(found)) => found,
        _ => Vec::new(),
    }
}

impl HostEngine {
    /// The engine `runtime` as it answers now, or as it answered less than
    /// a minute ago.
    pub(crate) async fn facts(&self, runtime: RuntimeKind) -> EngineFacts {
        if let Some((at, facts)) = self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            && facts.runtime == runtime
            && at.elapsed() < KEEP
        {
            return facts.clone();
        }
        let driver = super::RuntimeComposition::new().driver(runtime);
        let mut facts = match tokio::time::timeout(PATIENCE, driver.probe()).await {
            Ok(probe) => EngineFacts::of(&probe),
            Err(_) => EngineFacts {
                runtime,
                version: None,
                compose: None,
                compose_version: None,
                problem: Some(format!(
                    "the engine did not answer within {} seconds",
                    PATIENCE.as_secs()
                )),
                apparmor: None,
                recursive_read_only: false,
                unloaded_profiles: Vec::new(),
            },
        };
        if runtime == RuntimeKind::PodmanCompose {
            facts.apparmor =
                crate::adapters::runtime::podman_apparmor::container_apparmor(facts.release());
        }
        facts.recursive_read_only =
            runtime == RuntimeKind::DockerCompose && recursive_read_only(runtime).await;
        if facts.problem.is_none() {
            facts.unloaded_profiles = unloaded_profiles(runtime).await;
        }
        *self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((Instant::now(), facts.clone()));
        facts
    }
}
