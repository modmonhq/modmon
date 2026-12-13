//! Stable identities and metrics ports for a table's tunnel connectors.

use std::ops::RangeInclusive;

use super::{IngressTable, TableTunnel, connector_service};

/// The Compose service of a connector replica. Replica zero keeps the original
/// single connector's name.
#[must_use]
pub fn connector_replica_service(table: &str, index: u16) -> String {
    let service = connector_service(table);
    if index == 0 {
        service
    } else {
        format!("{service}-{index}")
    }
}

fn reserved_ports(tunnel: &TableTunnel) -> Option<RangeInclusive<u16>> {
    let start = tunnel.metrics_port?;
    let offset = tunnel.replicas.checked_sub(1)?;
    Some(start..=start.saturating_add(offset))
}

/// The connector replicas with reserved metrics ports, by zero-based index.
pub fn connector_ports(tunnel: &TableTunnel) -> impl Iterator<Item = (u16, u16)> + use<> {
    (0..tunnel.replicas).zip(reserved_ports(tunnel).into_iter().flatten())
}

/// Reserve a contiguous range for `table`, keeping its previous start if it
/// fits. When moving, keep its old ports free for connectors still running
/// during the roll. Every port held by another table is unavailable.
#[must_use]
pub fn allocate_connector_ports(
    table: &str,
    previous: Option<&IngressTable>,
    tables: &[(String, IngressTable)],
    ports: RangeInclusive<u16>,
    replicas: u16,
) -> Option<u16> {
    let offset = replicas.checked_sub(1)?;
    let latest = ports.end().checked_sub(offset)?;
    let mut start = *ports.start();
    if ports.is_empty() || start > latest {
        return None;
    }

    let mut taken = tables
        .iter()
        .filter(|(name, _)| name != table)
        .filter_map(|(_, other)| reserved_ports(other.tunnel.as_ref()?))
        .collect::<Vec<_>>();
    if let Some(old) = previous.and_then(|table| reserved_ports(table.tunnel.as_ref()?)) {
        let port = *old.start();
        if (start..=latest).contains(&port)
            && !taken
                .iter()
                .any(|other| port <= *other.end() && *other.start() <= port + offset)
        {
            return Some(port);
        }
        taken.push(old);
    }

    taken.sort_unstable_by_key(|range| *range.start());
    for other in taken {
        if start + offset < *other.start() {
            break;
        }
        if start <= *other.end() {
            start = other.end().checked_add(1)?;
            if start > latest {
                return None;
            }
        }
    }
    Some(start)
}

#[cfg(test)]
mod tests {
    use serde_yaml_ng::Value;

    use super::*;
    use crate::domain::cluster_ingress::proxy_compose;

    fn table(metrics_port: Option<u16>, replicas: u16) -> IngressTable {
        IngressTable {
            network: "ingress".to_owned(),
            routes: Vec::new(),
            certificate: None,
            engine_network: None,
            tunnel: Some(TableTunnel {
                token: "tunnel-token".to_owned(),
                image: "cloudflared:test".to_owned(),
                metrics_port,
                replicas,
                generation: 0,
            }),
        }
    }

    #[test]
    fn stable_service_names_and_ports() -> Result<(), Box<dyn std::error::Error>> {
        let service = connector_service("shop");
        assert_eq!(connector_replica_service("shop", 0), service);
        assert_eq!(connector_replica_service("shop", 1), format!("{service}-1"));
        let table = table(Some(7960), 3);
        let tunnel = table.tunnel.as_ref().ok_or("test table has no tunnel")?;
        assert_eq!(
            connector_ports(tunnel).collect::<Vec<_>>(),
            [(0, 7960), (1, 7961), (2, 7962)],
        );
        Ok(())
    }

    #[test]
    fn compose_renders_separate_connectors() -> Result<(), Box<dyn std::error::Error>> {
        let table = table(Some(7960), 2);
        let serving = [("shop", &table)];
        let compose = proxy_compose("/ingress", "traefik:test", &serving)?;
        let compose: Value = serde_yaml_ng::from_str(&compose)?;
        let services = compose["services"]
            .as_mapping()
            .ok_or("missing services mapping")?;
        assert_eq!(services.len(), 3);
        for (index, port) in [(0, 7960), (1, 7961)] {
            let name = connector_replica_service("shop", index);
            let service = services
                .get(name.as_str())
                .ok_or("missing connector service")?;
            let command = service["command"]
                .as_sequence()
                .ok_or("missing connector command")?;
            let metrics = format!("127.0.0.1:{port}");
            assert!(command.windows(2).any(|pair| {
                pair[0].as_str() == Some("--metrics") && pair[1].as_str() == Some(metrics.as_str())
            }));
            assert_eq!(
                service["labels"]["io.mm.token-generation"].as_str(),
                Some("0")
            );
        }
        Ok(())
    }

    #[test]
    fn reuses_previous_start_when_resizing() {
        let previous = table(Some(7965), 2);
        let tables = [
            ("shop".to_owned(), previous.clone()),
            ("other".to_owned(), table(Some(7968), 2)),
        ];
        for replicas in [1, 3] {
            assert_eq!(
                allocate_connector_ports("shop", Some(&previous), &tables, 7960..=7999, replicas),
                Some(7965),
            );
        }
        assert_eq!(
            allocate_connector_ports("shop", Some(&previous), &tables, 7960..=7999, 4),
            Some(7960),
        );
    }

    #[test]
    fn finds_the_first_contiguous_gap_after_other_tables() {
        let tables = [
            ("later".to_owned(), table(Some(7965), 2)),
            ("earlier".to_owned(), table(Some(7961), 2)),
            ("unallocated".to_owned(), table(None, 3)),
        ];
        let previous = table(Some(7962), 1);
        assert_eq!(
            allocate_connector_ports("shop", Some(&previous), &tables, 7960..=7968, 2),
            Some(7963),
        );
        assert_eq!(
            allocate_connector_ports("shop", None, &tables, 7960..=7968, 3),
            None,
        );
    }

    #[test]
    fn relocating_a_range_avoids_all_ports_of_its_running_connectors() {
        let previous = table(Some(7962), 2);
        let tables = [("other".to_owned(), table(Some(7965), 1))];
        assert_eq!(
            allocate_connector_ports("shop", Some(&previous), &tables, 7960..=7969, 4),
            Some(7966),
        );
        assert_eq!(
            allocate_connector_ports("shop", Some(&previous), &tables, 7960..=7968, 4),
            None,
        );
        assert_eq!(
            allocate_connector_ports("shop", Some(&previous), &[], 7963..=7969, 2),
            Some(7964),
        );
    }

    #[test]
    fn rejects_out_of_range_and_overflowing_allocations() {
        let previous = table(Some(u16::MAX), 1);
        assert_eq!(
            allocate_connector_ports("shop", Some(&previous), &[], 65534..=65535, 2),
            None,
        );
        assert_eq!(
            allocate_connector_ports("shop", None, &[], 65534..=65535, 3),
            None,
        );
        assert_eq!(
            allocate_connector_ports("shop", None, &[], 7960..=7999, 0),
            None,
        );
        let taken = [("other".to_owned(), table(Some(u16::MAX), 2))];
        assert_eq!(
            allocate_connector_ports("shop", None, &taken, 65534..=65535, 2),
            None,
        );
    }
}
