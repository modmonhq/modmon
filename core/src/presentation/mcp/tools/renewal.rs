use super::*;

impl McpServer {
    pub(super) async fn renewal_plan(
        &self,
        request: McpServiceRestartPlanRequest,
        renewal: ServiceRenewal,
    ) -> CallToolResult {
        let operation = format!("service_{}_plan", renewal.verb());
        let commands = || restart_commands(&request.scope.environment, &request.service, renewal);
        let context = match self
            .authorize(
                (&operation, false),
                &request.scope,
                (AgentAction::Plan, None),
                commands,
            )
            .await
        {
            Ok(context) => context,
            Err(refusal) => return refusal,
        };
        let semantic = request_hash(&(&context.scope, &request.service));
        let result = self
            .bounded(
                self.use_cases
                    .plan_service_restart(&context, (&request.service, renewal)),
            )
            .await
            .and_then(|plan| {
                let plan_hash = direct_plan_hash(&plan)?;
                self.review(
                    &context,
                    (review_kind(renewal), AgentAction::ServiceRestart),
                    (plan_hash, semantic),
                    plan,
                    commands(),
                )
            });
        self.complete(&context, &operation, false, None, result)
    }

    pub(super) async fn renewal_apply(
        &self,
        request: McpServiceRestartApplyRequest,
        renewal: ServiceRenewal,
    ) -> CallToolResult {
        let operation = format!("service_{}_apply", renewal.verb());
        let context = match self
            .authorize(
                (&operation, true),
                &request.scope,
                (AgentAction::ServiceRestart, None),
                || restart_commands(&request.scope.environment, &request.service, renewal),
            )
            .await
        {
            Ok(context) => context,
            Err(refusal) => return refusal,
        };
        let plan_hash = request.plan_hash.clone();
        let semantic = request_hash(&(&context.scope, &request.service));
        let reviewed = self.consume_review(
            review_kind(renewal),
            &plan_hash,
            &request.approval_token,
            &request.confirmation,
            &semantic,
        );
        let result =
            match reviewed.and_then(|()| self.begin_mutation(&context, &operation, &plan_hash)) {
                Ok(()) => {
                    self.bounded_as(
                        &operation,
                        self.use_cases.apply_service_restart(
                            &context,
                            (&request.service, renewal),
                            &plan_hash,
                        ),
                    )
                    .await
                }
                Err(error) => Err(error),
            };
        self.complete(&context, &operation, true, Some(&plan_hash), result)
    }
}

const fn review_kind(renewal: ServiceRenewal) -> ReviewKind {
    match renewal {
        ServiceRenewal::Restart => ReviewKind::ServiceRestart,
        ServiceRenewal::Recreate => ReviewKind::ServiceRecreate,
    }
}
