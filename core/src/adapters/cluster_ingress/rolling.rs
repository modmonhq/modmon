//! Changes a node's tunnel connectors without stopping the last ready one.

use std::collections::{BTreeMap, BTreeSet};

use futures_util::future::join_all;

use super::{IngressKeeper, START_PATIENCE, ready_connections};
use crate::domain::cluster_ingress::{
    IngressTable, connector_ports, connector_replica_service, tunnel_hosts,
};
use crate::domain::error::MmError;

impl IngressKeeper {
    /// Rolls the connectors after their new table and files are on disk.
    /// The caller serializes Compose operations, then converges to remove
    /// retired services, or restores the old files and services on failure.
    pub(super) async fn roll_connectors(
        &self,
        table: &str,
        previous: Option<&IngressTable>,
        desired: &IngressTable,
    ) -> Result<(), MmError> {
        let Some(previous) = previous else {
            return Ok(());
        };
        let (Some(before), Some(after)) = (&previous.tunnel, &desired.tunnel) else {
            return Ok(());
        };
        if before.replicas <= 1 && after.replicas <= 1 {
            return Ok(());
        }
        let mut live = connector_ports(before).collect::<BTreeMap<_, _>>();
        let wanted = connector_ports(after).collect::<BTreeMap<_, _>>();
        if live.is_empty() || wanted.is_empty() {
            return Ok(());
        }
        let config_changed = before.generation != after.generation
            || before.image != after.image
            || tunnel_hosts(&previous.routes) != tunnel_hosts(&desired.routes);
        let mut pending = wanted
            .iter()
            .map(|(&index, &port)| (index, port))
            .filter(|(index, port)| config_changed || live.get(index) != Some(port))
            .collect::<Vec<_>>();
        let shrinking = live.keys().any(|index| !wanted.contains_key(index));
        if pending.is_empty() && !shrinking {
            return Ok(());
        }

        let tables = self.tables()?;
        let serving = tables
            .iter()
            .map(|(name, routes)| (name.as_str(), routes))
            .collect::<Vec<_>>();
        let (compose, _) = self.prepare(&serving)?;

        // During rollback some services can already be on the desired
        // range: the failed forward roll never got as far as replacing
        // them. A relocated range is disjoint from the previous one.
        if before.metrics_port != after.metrics_port {
            for index in ready_replicas(&wanted).await {
                live.insert(index, wanted[&index]);
            }
        }

        while !pending.is_empty() {
            // Retiring connectors remain available until converge removes
            // them. Recheck readiness before each replacement.
            let ready = ready_replicas(&live).await;
            let Some(position) = next_replacement(&pending, &live, &ready) else {
                return Err(MmError::RuntimeResponse {
                    message: format!(
                        "cannot update the remaining Cloudflare Tunnel connectors for {table}: their new metrics ports are still in use or the update would stop the last ready connector on this node"
                    ),
                });
            };
            let (index, port) = pending.remove(position);
            self.start_connector(&compose, table, index, port).await?;
            live.insert(index, port);
        }
        if shrinking
            && let Some((&index, &port)) = wanted.first_key_value()
            && ready_replicas(&wanted).await.is_empty()
        {
            // A scale-down alone may leave only stopped connectors. Start
            // a retained one before converge removes the old listeners.
            self.start_connector(&compose, table, index, port).await?;
        }
        Ok(())
    }

    async fn start_connector(
        &self,
        compose: &str,
        table: &str,
        index: u16,
        port: u16,
    ) -> Result<(), MmError> {
        let service = connector_replica_service(table, index);
        self.engine(
            &self.compose_args(compose, &["up", "--detach", "--no-deps", &service]),
            START_PATIENCE,
        )
        .await?;
        self.wait_connected(table, port).await
    }
}

async fn ready_replicas(ports: &BTreeMap<u16, u16>) -> BTreeSet<u16> {
    join_all(ports.iter().map(|(&index, &port)| async move {
        (ready_connections(port).await.unwrap_or_default() > 0).then_some(index)
    }))
    .await
    .into_iter()
    .flatten()
    .collect()
}

/// Prefer an addition, then a nonready connector. A ready connector can
/// only be replaced while a different connector is ready. A reassigned
/// port must be free so its old listener cannot pass the readiness check.
fn next_replacement(
    pending: &[(u16, u16)],
    live: &BTreeMap<u16, u16>,
    ready: &BTreeSet<u16>,
) -> Option<usize> {
    pending
        .iter()
        .enumerate()
        .filter(|&(_, &(index, port))| {
            (ready.len() > 1 || !ready.contains(&index))
                && !live
                    .iter()
                    .any(|(&other, &bound)| other != index && bound == port)
        })
        .min_by_key(|&(_, &(index, _))| (live.contains_key(&index), ready.contains(&index)))
        .map(|(position, _)| position)
}

#[cfg(test)]
mod tests {
    use super::next_replacement;

    #[test]
    fn replaces_an_unready_replica_before_the_only_ready_one() {
        let pending = [(1, 7960), (2, 7961)];
        let live = pending.into();
        assert_eq!(next_replacement(&pending, &live, &[1].into()), Some(1));
        assert_eq!(next_replacement(&pending, &live, &[1, 2].into()), Some(0));
        assert_eq!(
            next_replacement(&pending, &live, &Default::default()),
            Some(0)
        );
    }

    #[test]
    fn keeps_the_last_ready_replica_until_another_is_ready() {
        let pending = [(1, 7960)];
        let live = [(1, 7960), (2, 7961)].into();
        assert_eq!(next_replacement(&pending, &live, &[1].into()), None);
        // Replica 2 can be newly started or waiting to be removed.
        assert_eq!(next_replacement(&pending, &live, &[1, 2].into()), Some(0));
    }

    #[test]
    fn adds_new_replicas_first_when_their_ports_are_free() {
        let pending = [(1, 7960), (2, 7961), (3, 7962)];
        let live = [(1, 7960), (2, 7961)].into();
        assert_eq!(next_replacement(&pending, &live, &[1].into()), Some(2));
    }

    #[test]
    fn moves_the_old_listener_before_reusing_its_port() {
        let pending = [(1, 7960), (2, 7961), (3, 7962)];
        let live = [(1, 7962), (2, 7963)].into();
        assert_eq!(next_replacement(&pending, &live, &[1].into()), Some(1));
        let live = [(1, 7962), (2, 7961)].into();
        let pending = [(1, 7960), (3, 7962)];
        assert_eq!(next_replacement(&pending, &live, &[1, 2].into()), Some(0));
        let live = [(1, 7960), (2, 7961)].into();
        assert_eq!(next_replacement(&pending, &live, &[1, 2].into()), Some(1));
    }
}
