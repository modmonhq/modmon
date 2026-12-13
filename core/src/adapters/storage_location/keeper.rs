//! Starts the containers that could not start because a storage location
//! they use was not mounted, once it is.
//!
//! A located volume's directory is on the location's disk. While the disk
//! is away the directory does not exist, so the engine fails to mount the
//! volume and leaves the container created instead of writing to the disk
//! below. It does not try again: its restart policy covers a container
//! that ran and stopped. So `mmd` looks for such containers and starts them
//! once their locations are mounted.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::app::ports::RuntimeDriver;
use crate::domain::error::MmError;
use crate::domain::storage_location::{CONTAINER_LABEL, waits_for};

const LOOK_EVERY: Duration = Duration::from_secs(20);

pub struct LocationKeeper {
    runtime: Arc<dyn RuntimeDriver>,
    host_policy: PathBuf,
}

impl LocationKeeper {
    #[must_use]
    pub fn new(runtime: Arc<dyn RuntimeDriver>, host_policy: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            runtime,
            host_policy,
        })
    }

    /// Looks every few seconds for as long as the process lives. On a host
    /// whose policy declares no location it asks the engine nothing.
    pub async fn run(self: Arc<Self>) {
        loop {
            tokio::time::sleep(LOOK_EVERY).await;
            if let Err(error) = self.look().await {
                tracing::debug!(%error, "looking for containers that wait for a storage location failed");
            }
        }
    }

    /// One look: every container whose locations are all usable now is
    /// started. Returns the names of the ones it started.
    pub async fn look(&self) -> Result<Vec<String>, MmError> {
        let (policy, _) = crate::adapters::remote::load_host_policy(&self.host_policy)?;
        if policy.storage.is_empty() {
            return Ok(Vec::new());
        }
        let host = super::inspect_locations(&policy);
        let mut started = Vec::new();
        for container in self.runtime.waiting_containers(CONTAINER_LABEL).await? {
            let needs = waits_for(&container);
            let ready = !needs.is_empty()
                && needs.iter().all(|name| {
                    host.locations
                        .get(name)
                        .is_some_and(|state| state.usable().is_ok())
                });
            if !ready {
                continue;
            }
            match self.runtime.start_container(&container.id).await {
                Ok(()) => {
                    tracing::warn!(
                        container = %container.name,
                        locations = %container.storage,
                        "started a container that waited for its storage locations"
                    );
                    started.push(container.name);
                }
                Err(error) => tracing::warn!(
                    container = %container.name,
                    locations = %container.storage,
                    %error,
                    "a container that waits for its storage locations did not start"
                ),
            }
        }
        Ok(started)
    }
}
