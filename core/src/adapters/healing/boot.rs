//! The engine normally restores the stack. A failed start (for example
//! before the mesh address exists) can leave a container outside its
//! restart loop. Reuse the health watch's inspections during host boot.

use super::*;
use crate::domain::ownership::{LABEL_ENVIRONMENT, LABEL_PROJECT_ID};
use serde_json::Value;

fn booting() -> bool {
    // Not time since mmd started: an upgrade must not replay boot recovery.
    #[cfg(target_os = "linux")]
    {
        rustix::time::clock_gettime(rustix::time::ClockId::Boottime).tv_sec < 600
    }
    #[cfg(not(target_os = "linux"))]
    false
}

pub(super) fn needs_start(row: &Value) -> bool {
    let state = &row["State"];
    let labels = &row["Config"]["Labels"];
    // Storage keepers check the actual mounts before starting these.
    if !matches!(state["Status"].as_str(), Some("created" | "exited"))
        || state["Running"] != false
        || !labels[crate::domain::storage_location::CONTAINER_LABEL].is_null()
        || !labels[crate::domain::shared_storage::STORAGE_LABEL].is_null()
    {
        return false;
    }
    match row["HostConfig"]["RestartPolicy"]["Name"].as_str() {
        Some("always") => true,
        // Exit code alone cannot distinguish a deliberate stop.
        Some("unless-stopped") => state["Error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()),
        _ => false,
    }
}

impl Healer {
    pub(super) fn restore_boot(
        self: &Arc<Self>,
        host: &Arc<dyn HealHost>,
        environment: &WatchedEnvironment,
        service: &WatchedService,
        containers: &[Seen],
        leaving: &BTreeSet<String>,
        held: &BTreeSet<String>,
    ) {
        if !booting() {
            return;
        }
        let key = service_key(&environment.scope, service);
        let mut attempts = locked(&self.boot_attempts);
        let Some(container) = containers.iter().find(|c| {
            c.boot_start
                && c.stack == service.stack
                && c.service == service.service
                && !leaving.contains(&c.id)
                && !held.contains(&c.id)
                && attempts
                    .get(&c.id)
                    .is_none_or(|last| last.elapsed() >= Duration::from_secs(30))
        }) else {
            return;
        };
        if !locked(&self.restarting).insert(key.clone()) {
            return;
        }
        let id = container.id.clone();
        attempts.insert(id.clone(), Instant::now());
        let (healer, host, scope) = (self.clone(), host.clone(), environment.scope.clone());
        tokio::spawn(async move {
            if let Err(error) = host.boot_start(&scope, &id).await {
                tracing::warn!(%error, container = %id, "boot recovery failed");
            }
            locked(&healer.restarting).remove(&key);
        });
    }

    /// Recheck after taking the daemon's engine turn. Never use a name
    /// that could now refer to a replacement.
    pub(crate) async fn start_if_waiting(
        &self,
        scope: &RemoteScope,
        id: &str,
    ) -> Result<(), MmError> {
        let Some(engine) = &self.engine else {
            return Ok(());
        };
        let Some(row) = engine
            .json_if_found(&format!("/containers/{id}/json"))
            .await?
        else {
            return Ok(());
        };
        let labels = &row["Config"]["Labels"];
        if labels[LABEL_PROJECT_ID] != scope.project_id.0.to_string()
            || labels[LABEL_ENVIRONMENT] != scope.environment
            || !needs_start(&row)
            || crate::adapters::leaving::leaving_ids(&self.state_root)
                .iter()
                .any(|item| item == id)
        {
            return Ok(());
        }
        self.runtime.start_container(id).await?;
        tracing::info!(container = %id, "restored a stack container at boot");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn boot_recovers_failed_starts_without_undoing_stops_or_bypassing_storage() {
        let mut row = json!({
            "State": {"Status":"exited", "Running":false, "Error":"", "ExitCode":137},
            "Config":{"Labels":{}},
            "HostConfig":{"RestartPolicy":{"Name":"unless-stopped"}}
        });
        assert!(!needs_start(&row));
        row["State"]["Error"] = json!("cannot assign requested address");
        assert!(needs_start(&row));
        row["State"]["Status"] = json!("created");
        assert!(needs_start(&row));
        for policy in ["no", "on-failure", ""] {
            row["HostConfig"]["RestartPolicy"]["Name"] = json!(policy);
            assert!(!needs_start(&row));
        }
        row["HostConfig"]["RestartPolicy"]["Name"] = json!("always");
        row["State"]["Error"] = json!("");
        assert!(needs_start(&row));
        for label in ["io.mm.shared-storage", "io.mm.storage-locations"] {
            row["Config"]["Labels"] = json!({(label):"disk"});
            assert!(!needs_start(&row));
        }
        row["Config"]["Labels"] = json!({});
        row["State"]["Status"] = json!("running");
        row["State"]["Running"] = json!(true);
        assert!(!needs_start(&row));
    }
}
