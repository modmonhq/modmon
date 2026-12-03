//! Containers a deployment creates again because they run under another
//! AppArmor profile than new ones get (`domain::remote::profile_drift`).

use super::*;
use crate::domain::remote::ProfileDrift;

impl DeploymentService {
    /// What the plan's stacks and ingress run under another profile than
    /// new containers get here. A look that fails finds nothing.
    pub(super) async fn planned_apparmor_recreates(
        &self,
        plan: &DeploymentPlan,
    ) -> Vec<ProfileDrift> {
        let Ok(target) = self.ports.targets.resolve_target(&plan.target_name) else {
            return Vec::new();
        };
        let mut targets = plan
            .stacks
            .iter()
            .map(|stack| stack_runtime_target(plan, &target, stack, None, false))
            .collect::<Vec<_>>();
        targets.extend(
            (plan.static_ingress.iter())
                .map(|ingress| ingress_runtime_target(plan, &target, ingress)),
        );
        let mut found = Vec::new();
        for runtime_target in &targets {
            found.extend(self.apparmor_drift(runtime_target).await);
        }
        found
    }

    /// Creates again the containers of the target's services that run
    /// under another profile than new ones get: as many of each as `plan`
    /// runs here, or one of each for the ingress (`None`).
    pub(super) async fn recreate_apparmor_drift(
        &self,
        plan: Option<&DeploymentPlan>,
        runtime_target: &RuntimeTarget,
    ) -> Result<(), MmError> {
        let drifted = self.apparmor_drift(runtime_target).await;
        if drifted.is_empty() {
            return Ok(());
        }
        let counts = match plan {
            Some(plan) => self.apply_counts(plan, runtime_target).await?,
            None => BTreeMap::new(),
        };
        let services = drifted
            .into_iter()
            .inspect(|drift| tracing::info!(stack = %drift.stack, service = %drift.service, recorded = %drift.recorded, expected = %drift.expected, "recreating containers under the host's AppArmor profile"))
            .map(|drift| drift.service)
            .filter(|service| counts.get(service) != Some(&0))
            .collect::<Vec<_>>();
        if services.is_empty() {
            return Ok(());
        }
        self.ports
            .runtime
            .recreate_services(runtime_target, &services, &counts)
            .await
    }

    /// Whether every container of the target runs under the profile a new
    /// one gets here.
    pub(super) async fn apparmor_current(&self, runtime_target: &RuntimeTarget) -> bool {
        self.apparmor_drift(runtime_target).await.is_empty()
    }

    async fn apparmor_drift(&self, runtime_target: &RuntimeTarget) -> Vec<ProfileDrift> {
        match self.ports.runtime.apparmor_drift(runtime_target).await {
            Ok(drift) => drift,
            Err(error) => {
                tracing::warn!(stack = %runtime_target.stack_name, %error, "could not tell which AppArmor profile the containers run under");
                Vec::new()
            }
        }
    }
}
