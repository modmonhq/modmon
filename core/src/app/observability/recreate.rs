//! `mm service recreate` on the host that runs the service, behind the
//! same selection and authorization as a restart.

use super::{RuntimeOperationsService, select_module, select_target};
use crate::app::{DeploymentService, WorkspaceSelection};
use crate::domain::error::MmError;
use crate::domain::observability::{
    AuthorizationRequest, RestartOutcome, RestartRequest, RuntimeOperation, ServiceRenewal,
};

impl RuntimeOperationsService {
    /// Replaces a service's containers with new ones from the deployed
    /// configuration through `deployment`, which ran it here last.
    pub async fn recreate(
        &self,
        selection: &WorkspaceSelection,
        mut request: RestartRequest,
        deployment: &DeploymentService,
    ) -> Result<RestartOutcome, MmError> {
        ServiceRenewal::Recreate
            .check(&request)
            .map_err(|message| MmError::Environment { message })?;
        let (document, _, targets) = self.application.runtime_operation_context(selection)?;
        let target = select_target(&document, &targets, &request.selector)?;
        let module = select_module(&document, &request.selector, &target.stack_name)?;
        request.selector.module = Some(module.clone());
        self.authorizer.authorize(&AuthorizationRequest {
            principal: request.approval.principal.clone(),
            source: request.approval.source.clone(),
            operation: RuntimeOperation::Restart,
            project_id: document.config.project.id,
            environment: target.environment.clone(),
            selector: Some(request.selector.clone()),
            approved_high_risk: request.approval.approved_high_risk,
        })?;
        let mut outcome = deployment
            .recreate_service(selection, (&target.stack_name, &request.selector.service))
            .await?;
        outcome.identity.module = Some(module);
        tracing::info!(
            principal = %request.approval.principal,
            source = %request.approval.source,
            environment = %target.environment,
            stack = %target.stack_name,
            service = %request.selector.service,
            containers = outcome.containers.len(),
            "service recreated"
        );
        Ok(outcome)
    }
}
