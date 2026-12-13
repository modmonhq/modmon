//! The keeper's look at the proxy's Compose project: a proxy or connector
//! container that is gone or stopped is started again.

use std::time::{Duration, Instant};

use super::{IngressKeeper, PROXY_CONTAINER, Written};
use crate::adapters::node_files::engine_program;
use crate::domain::cluster_ingress::{
    COMPOSE_FILE, IngressTable, PROXY_PROJECT, connector_ports, connector_replica_service,
};
use crate::domain::discovery::PROXY_DOWN_CHARS;
use crate::domain::error::MmError;

fn connectors(tables: &[(String, IngressTable)]) -> impl Iterator<Item = (&str, String)> {
    tables.iter().flat_map(|(name, routes)| {
        routes
            .tunnel
            .iter()
            .flat_map(connector_ports)
            .map(move |(index, _)| {
                let service = connector_replica_service(name, index);
                (name.as_str(), format!("{PROXY_PROJECT}-{service}-1"))
            })
    })
}

/// When the keeper last looked at the containers, and what it found.
#[derive(Default)]
pub(super) struct Looks {
    looked: Option<Instant>,
    down: Option<String>,
    failed: bool,
}

impl Looks {
    pub(super) const fn refreshed(&mut self, ok: bool) {
        self.failed = !ok;
    }
}

impl IngressKeeper {
    /// Looks at the proxy's containers when it is time to, or the last
    /// refresh failed, and starts the Compose project again when one of
    /// them does not run. Fails while they do not run.
    pub(super) async fn keep_running(
        &self,
        written: &mut Written,
        looks: &mut Looks,
    ) -> Result<(), MmError> {
        // A publish waits on refresh, which runs after this check.
        let Ok(_turn) = self.compose.try_lock() else {
            return Ok(());
        };
        let due = looks
            .looked
            .is_none_or(|at| at.elapsed() >= self.options.look_every)
            || (looks.failed && looks.down.is_none());
        if !due {
            return looks
                .down
                .clone()
                .map_or(Ok(()), |message| Err(MmError::RuntimeResponse { message }));
        }
        looks.looked = Some(Instant::now());
        looks.down = self.start_stopped(written).await;
        self.names.proxy_down(looks.down.clone());
        looks
            .down
            .clone()
            .map_or(Ok(()), |message| Err(MmError::RuntimeResponse { message }))
    }

    /// Starts the proxy's Compose project again when one of its containers
    /// does not run; says why it still does not.
    async fn start_stopped(&self, written: &mut Written) -> Option<String> {
        let tables = match self.tables() {
            Ok(tables) if !tables.is_empty() => tables,
            Ok(_) => return None,
            Err(error) => {
                tracing::warn!(%error, "the ingress keeper cannot read its tables");
                return None;
            }
        };
        // A running connector can hide wrong ownership until its next
        // restart. Repair the existing files even when Compose is idle.
        for (name, table) in &tables {
            if table
                .tunnel
                .as_ref()
                .is_some_and(|t| t.metrics_port.is_some())
                && let Err(error) = self.options.ensure_connector_access(name)
            {
                return Some(format!("MM_TUNNEL_NOT_CONNECTED: {error}"));
            }
        }
        let stopped = match self.stopped(&tables).await {
            Ok(stopped) if !stopped.is_empty() => stopped,
            Ok(_) => return None,
            Err(error) => {
                tracing::warn!(%error, "the ingress keeper cannot look at the proxy's containers");
                return None;
            }
        };
        for (name, container) in connectors(&tables) {
            if stopped.contains(&container) {
                let reason = self.connector_failure(name, &container).await;
                tracing::warn!(code = "MM_TUNNEL_NOT_CONNECTED", %container, %reason, "tunnel connector is down");
            }
        }
        tracing::warn!(containers = ?stopped, "the ingress proxy's containers do not run; the node starts them again");
        written.input = None;
        match self.converge(None, true).await {
            Ok(()) => {
                if stopped.iter().any(|name| name != PROXY_CONTAINER) {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    let remaining = match self.stopped(&tables).await {
                        Ok(remaining) => remaining,
                        Err(error) => return Some(self.down(&stopped, &error)),
                    };
                    for (name, container) in connectors(&tables) {
                        if remaining.contains(&container) {
                            let reason = self.connector_failure(name, &container).await;
                            return Some(format!("MM_TUNNEL_NOT_CONNECTED: {container}: {reason}"));
                        }
                    }
                }
                tracing::info!("the ingress proxy's containers run again");
                None
            }
            Err(error) => Some(self.down(&stopped, &error)),
        }
    }

    /// The containers of the proxy's project that the tables call for and
    /// that are gone or do not run.
    async fn stopped(&self, tables: &[(String, IngressTable)]) -> Result<Vec<String>, MmError> {
        let mut wanted = vec![PROXY_CONTAINER.to_owned()];
        wanted.extend(connectors(tables).map(|(_, name)| name));
        let mut args = vec![
            "inspect",
            "--type",
            "container",
            "--format",
            "{{.Name}} {{.State.Running}}",
        ];
        args.extend(wanted.iter().map(String::as_str));
        let output = crate::adapters::node_files::engine(
            self.process.as_ref(),
            self.options.engine,
            &args,
            Duration::from_secs(30),
        )
        .await?;
        let running = output
            .stdout
            .lines()
            .filter_map(|line| line.split_once(' '))
            .filter(|(_, running)| running.trim() == "true")
            .map(|(name, _)| name.trim_start_matches('/').to_owned())
            .collect::<Vec<_>>();
        Ok(wanted
            .into_iter()
            .filter(|name| !running.contains(name))
            .collect())
    }

    /// What is wrong with the proxy of this node, for the nodes whose
    /// leaves wait on it and for `mm doctor`.
    fn down(&self, stopped: &[String], error: &MmError) -> String {
        let node = self
            .names
            .node_name()
            .map_or_else(|| "this node".to_owned(), |node| format!("node '{node}'"));
        let compose = self.options.root.join(COMPOSE_FILE);
        let fault = format!(
            "the ingress proxy on {node} does not run ({} gone or stopped) and could not be started again: {error}. `{} compose --project-name {PROXY_PROJECT} --file {} up --detach` on the node shows why; mmd tries again every {} s",
            stopped.join(", "),
            engine_program(self.options.engine),
            compose.display(),
            self.options.look_every.as_secs().max(1)
        );
        fault.chars().take(PROXY_DOWN_CHARS).collect()
    }
}
