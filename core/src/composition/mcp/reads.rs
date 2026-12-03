//! `mm_read` of a cluster's nodes, mesh and deployments, and of what runs.

use super::*;

impl McpApplicationAdapter {
    /// What `mm key status` prints, and the command that upgrades the keys:
    /// changing a key is the user's own step.
    pub(super) fn read_keys(&self) -> Result<serde_json::Value, MmError> {
        let report = crate::composition::key_service(Some(&self.mm_home))?.status()?;
        json_value(serde_json::json!({
            "status": report,
            "upgrade": crate::app::UPGRADE_COMMAND,
        }))
    }

    /// What `mm target nodes` and `mm target mesh status` print, through
    /// the same reads.
    pub(super) async fn read_cluster(
        &self,
        context: &McpRequestContext,
        kind: McpReadKind,
        selection: &WorkspaceSelection,
    ) -> Result<serde_json::Value, MmError> {
        let Some(environment) = self.remote(selection, context)? else {
            return Err(MmError::Environment {
                message: format!(
                    "environment '{}' runs on this machine; nodes, their mesh, and their deployment records belong to a remote target",
                    context.scope.environment
                ),
            }
            .in_own_words());
        };
        match kind {
            McpReadKind::Deployments => json_value(environment.deployment_report().await),
            McpReadKind::Mesh if environment.is_cluster() => {
                json_value(environment.mesh_report().await)
            }
            McpReadKind::Mesh => Err(MmError::Environment {
                message: format!(
                    "target '{}' names one host, so it has no mesh; a mesh connects the hosts a target lists under nodes:",
                    environment.target()
                ),
            }
            .in_own_words()),
            _ => {
                let (nodes, addresses) =
                    tokio::join!(environment.node_reports(), environment.address_table());
                json_value(serde_json::json!({
                    "target": environment.target(),
                    "nodes": nodes,
                    "addresses": addresses,
                }))
            }
        }
    }

    pub(super) async fn read_runtime_snapshot(
        &self,
        context: &McpRequestContext,
        kind: McpReadKind,
        (cursor, limit): (Option<&str>, usize),
        runtime: &RuntimeComposition,
        selection: &WorkspaceSelection,
    ) -> Result<serde_json::Value, MmError> {
        let snapshot = self
            .gateway(selection, context, runtime)?
            .status(&self.approval())
            .await?;
        match kind {
            McpReadKind::Services => json_value(snapshot.stacks),
            McpReadKind::Routes => json_value(snapshot.ingress),
            McpReadKind::Operations => {
                let offset = decode_cursor(cursor)?;
                page_value(
                    snapshot
                        .recent_operations
                        .into_iter()
                        .map(|value| serde_json::to_value(value).map_err(state_json))
                        .collect::<Result<Vec<_>, _>>()?,
                    offset,
                    limit.min(self.config.maximum_page_size),
                )
            }
            McpReadKind::Names => json_value(snapshot.names.unwrap_or_default()),
            _ => Err(MmError::State {
                message: "unreachable MCP read category".to_owned(),
            }),
        }
    }

    /// `mm_read` of `health`: the runtime and the validation of the
    /// environment, and for one on this machine the readiness checks `mm
    /// doctor` lists. When its status cannot be read, the findings of `mm
    /// config validate` and the error that stopped it.
    pub(super) async fn read_health(
        &self,
        context: &McpRequestContext,
        runtime: &RuntimeComposition,
        selection: &WorkspaceSelection,
    ) -> Result<serde_json::Value, MmError> {
        let status = async {
            match self.gateway(selection, context, runtime) {
                Ok(gateway) => gateway.status(&self.approval()).await,
                Err(error) => Err(error),
            }
        };
        let (status, readiness) = tokio::join!(status, self.readiness(context, runtime, selection));
        let error = match status {
            Ok(snapshot) => {
                return json_value(serde_json::json!({
                    "runtime": snapshot.runtime, "validation": snapshot.validation,
                    "readiness": readiness,
                }));
            }
            Err(error) => error,
        };
        let Ok(mut validation) = crate::app::Application::read_only(
            crate::composition::project_documents(),
            crate::composition::environment_sources(),
            runtime.driver(context.scope.runtime),
            runtime.clock(),
        )
        .validate(selection)
        .map(|snapshot| snapshot.validation) else {
            return Err(error);
        };
        validation.push(crate::domain::diagnostic::Diagnostic::error(
            error.code(),
            error.agent_message(),
        ));
        json_value(serde_json::json!({
            "runtime": null, "validation": validation, "readiness": readiness,
        }))
    }

    /// The checks of this machine and the project that `mm doctor` lists,
    /// for an environment that runs here. The checks that ask remote hosts
    /// with the user's key, of the user's own keys, and for updates are left
    /// out; `mm_read` `nodes` asks a cluster's nodes as the agent.
    async fn readiness(
        &self,
        context: &McpRequestContext,
        runtime: &RuntimeComposition,
        selection: &WorkspaceSelection,
    ) -> Option<crate::domain::readiness::ReadinessReport> {
        if context.remote {
            return None;
        }
        let service = crate::composition::readiness_service(Some(&self.mm_home), runtime).ok()?;
        service.inspect(selection).await.readiness
    }
}
