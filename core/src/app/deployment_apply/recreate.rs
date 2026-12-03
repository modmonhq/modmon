//! `mm service recreate` on the host that runs the service: its containers
//! replaced by new ones from what the environment's last deployment here
//! gave the service, its files, environment, and secrets.

use super::*;
use crate::domain::observability::RestartOutcome;

impl DeploymentService {
    /// Replaces the containers of `service` of stack `stack` with new ones
    /// from the last deployment applied here, then waits until they are
    /// healthy. A node that runs none of a scaled service recreates
    /// nothing. Refused while a deployment holds the target, and when the
    /// environment's values changed since that deployment.
    pub async fn recreate_service(
        &self,
        selection: &WorkspaceSelection,
        (stack, service): (&str, &str),
    ) -> Result<RestartOutcome, MmError> {
        let (document, environment, target) = self.selected_target(selection)?;
        let _guard = self.ports.locks.acquire(target.definition.id)?;
        let deploy_first = format!("deploy it first: `mm deploy plan --environment {environment}`");
        let plan = self
            .ports
            .state
            .latest_successful_deployment_for_owner(
                document.config.project.id,
                &environment,
                target.definition.id,
            )?
            .ok_or_else(|| MmError::Environment {
                message: format!(
                    "'{environment}' has no finished deployment here to recreate '{service}' from; {deploy_first}"
                ),
            })?;
        validate_target(&plan, &target)?;
        let stack_plan = plan
            .stacks
            .iter()
            .find(|candidate| {
                candidate.stack == stack
                    && candidate
                        .artifact
                        .manifest
                        .services
                        .iter()
                        .any(|known| known.service == service && !known.is_job_only())
            })
            .ok_or_else(|| MmError::Environment {
                message: format!(
                    "the last deployment of '{environment}' here does not run service '{service}' of stack '{stack}'; {deploy_first}"
                ),
            })?;
        let review = self.ports.environments.review(selection).await?;
        if review.digest() != plan.environment_review.digest() {
            return Err(MmError::State {
                message: format!(
                    "the values or secrets of '{environment}' changed since its last deployment, and a recreate starts '{service}' with what that deployment gave it. Deploy the change instead: `mm deploy plan --environment {environment}`"
                ),
            });
        }
        let mut staged = self
            .prepare_environment(selection, &plan, OperationId::new())
            .await?;
        let runtime_target =
            stack_runtime_target(&plan, &target, stack_plan, staged.bundle(), false);
        let recreated = self
            .recreate_in(&document, &runtime_target, service, &plan)
            .await;
        let disposed = staged.dispose();
        let containers = recreated?;
        disposed?;
        Ok(RestartOutcome {
            runtime: self.ports.inspector.kind(),
            identity: crate::domain::runtime::ServiceIdentity {
                project_id: plan.project_id,
                environment,
                stack: stack.to_owned(),
                module: None,
                service: service.to_owned(),
            },
            containers,
            rolling: false,
            nodes: Vec::new(),
        })
    }

    /// The recreate itself, and the wait for the new containers: their ids.
    async fn recreate_in(
        &self,
        document: &crate::domain::config::ConfigDocument,
        runtime_target: &RuntimeTarget,
        service: &str,
        plan: &DeploymentPlan,
    ) -> Result<Vec<String>, MmError> {
        let services = [service.to_owned()];
        let counts = self.apply_counts(plan, runtime_target).await?;
        if counts.get(service) == Some(&0) {
            return Ok(Vec::new());
        }
        self.ports
            .runtime
            .recreate_services(runtime_target, &services, &counts)
            .await?;
        let environment = &runtime_target.environment;
        let deploy = document
            .config
            .environments
            .get(environment)
            .and_then(|config| config.deploy.as_ref());
        let timeout = crate::domain::config::DeployConfig::convergence_timeout(deploy).map_err(
            |problem| MmError::Environment {
                message: format!("environments.{environment}.deploy.convergence-timeout {problem}"),
            },
        )?;
        let outcome = self
            .ports
            .inspector
            .wait_for_services(
                runtime_target,
                &services,
                crate::domain::runtime::ConvergencePolicy {
                    timeout,
                    ..crate::domain::runtime::ConvergencePolicy::default()
                },
                crate::domain::runtime::ConvergenceCancellation::default(),
            )
            .await?;
        if outcome.state != crate::domain::runtime::ConvergenceState::Succeeded {
            return Err(MmError::RuntimeResponse {
                message: format!(
                    "service '{service}' was recreated and is not healthy: {}. `mm service logs {service}` shows why",
                    outcome
                        .message
                        .unwrap_or_else(|| format!("{:?}", outcome.state).to_lowercase())
                ),
            });
        }
        self.ports
            .runtime
            .service_container_ids(runtime_target, &services)
            .await
    }
}
