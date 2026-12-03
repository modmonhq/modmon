//! `mm_service_restart_plan` and `_apply`, and `mm_service_recreate_plan`
//! and `_apply`: `mm service restart` and `recreate` for an agent, through
//! the same gateway, as the agent on a remote host.

use super::*;
use crate::domain::mcp::McpServiceRestartPlan;
use crate::domain::observability::{RestartOutcome, RestartRequest, ServiceRenewal};

impl McpApplicationAdapter {
    async fn restart_plan(
        &self,
        context: &McpRequestContext,
        gateway: &crate::app::ServiceGateway,
        service: (&str, ServiceRenewal),
    ) -> Result<McpServiceRestartPlan, MmError> {
        let snapshot = gateway.status(&self.approval()).await?;
        McpServiceRestartPlan::of(&context.scope, context.remote, &snapshot, service)
    }

    pub(super) async fn plan_restart(
        &self,
        context: &McpRequestContext,
        service: (&str, ServiceRenewal),
    ) -> Result<McpServiceRestartPlan, MmError> {
        context.require(AgentAction::Plan, None)?;
        let runtime = self.runtime();
        let gateway = self.gateway(&self.selection(context), context, &runtime)?;
        self.restart_plan(context, &gateway, service).await
    }

    pub(super) async fn apply_restart(
        &self,
        context: &McpRequestContext,
        (service, renewal): (&str, ServiceRenewal),
        plan_hash: &str,
    ) -> Result<RestartOutcome, MmError> {
        context.require(AgentAction::ServiceRestart, None)?;
        let runtime = self.runtime();
        let gateway = self.gateway(&self.selection(context), context, &runtime)?;
        if self
            .restart_plan(context, &gateway, (service, renewal))
            .await?
            .plan_hash
            != plan_hash
        {
            let verb = renewal.verb();
            return Err(MmError::Security {
                message: format!(
                    "service '{service}' changed since the {verb} was reviewed; review the {verb} again with mm_service_{verb}_plan"
                ),
            }
            .in_own_words());
        }
        let request = RestartRequest {
            selector: ServiceSelector {
                stack: None,
                module: None,
                service: service.to_owned(),
                container: None,
            },
            approval: self.approval(),
        };
        match renewal {
            ServiceRenewal::Restart => gateway.restart(request).await,
            ServiceRenewal::Recreate => gateway.recreate(request).await,
        }
    }
}
