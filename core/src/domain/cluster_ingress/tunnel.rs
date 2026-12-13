//! A Cloudflare Tunnel in front of an environment's routes on a cluster
//! target: a connector next to the proxy on every ingress node, configured
//! by mm from the routes, reaching the proxy on the node's loopback address.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{IngressRoute, IngressTable};
use crate::domain::diagnostic::Diagnostic;

/// cloudflared 2026.8.1, which reads its token from a file
/// (`tunnel run --token-file`).
pub const DEFAULT_CLOUDFLARED_IMAGE: &str = "docker.io/cloudflare/cloudflared@sha256:d9ff527dc19799e24d3689058161fb01e752a24be1823577bae54c9c2489275f";

/// Cloudflare's total connector replica limit for one tunnel.
pub const MAX_TUNNEL_REPLICAS: u16 = 25;

pub const fn default_tunnel_replicas() -> u16 {
    1
}

pub const fn is_default_tunnel_replicas(replicas: &u16) -> bool {
    *replicas == default_tunnel_replicas()
}

pub fn deserialize_tunnel_replicas<'de, D>(deserializer: D) -> Result<u16, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let replicas = u16::deserialize(deserializer)?;
    validate_tunnel_replicas(replicas, 1).map_err(serde::de::Error::custom)?;
    Ok(replicas)
}

pub fn validate_tunnel_replicas(replicas: u16, ingress_nodes: usize) -> Result<(), String> {
    if !(1..=MAX_TUNNEL_REPLICAS).contains(&replicas) {
        return Err(format!(
            "ingress.cloudflared.replicas must be between 1 and {MAX_TUNNEL_REPLICAS} per ingress node"
        ));
    }
    if ingress_nodes > usize::from(MAX_TUNNEL_REPLICAS / replicas) {
        return Err(format!(
            "ingress.cloudflared.replicas sets {replicas} per node across {ingress_nodes} ingress nodes; Cloudflare allows at most {MAX_TUNNEL_REPLICAS} replicas per tunnel"
        ));
    }
    Ok(())
}

/// The port on the node's loopback address where the proxy takes the
/// requests of every tunnel.
pub const TUNNEL_PORT: u16 = 7955;

/// The ports on the node's loopback address the connectors' metrics and
/// readiness answer on, one each.
pub const METRICS_PORTS: RangeInclusive<u16> = 7960..=7999;

/// Under the ingress directory: one directory per environment with a
/// tunnel, holding the connector's configuration and token.
pub const TUNNELS_DIRECTORY: &str = "tunnels";
pub const CONNECTOR_CONFIG: &str = "config.yaml";
pub const CONNECTOR_TOKEN: &str = "token";
/// The user the connector runs as, and that owns its two files.
pub const CONNECTOR_USER: u32 = 65532;
/// Where the connector finds its two files.
pub const CONNECTOR_DIRECTORY: &str = "/etc/cloudflared";

/// An environment's tunnel as its configuration names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct SealedTunnel {
    /// The secret that holds the tunnel's token.
    pub token: String,
    /// The connector's image.
    pub image: String,
    /// The tunnel the token belongs to.
    pub id: String,
    /// The number of connectors on each ingress node.
    #[serde(
        default = "default_tunnel_replicas",
        skip_serializing_if = "is_default_tunnel_replicas",
        deserialize_with = "deserialize_tunnel_replicas"
    )]
    #[schemars(range(min = 1, max = 25))]
    pub replicas: u16,
    /// The nodes that keep ports 80 and 443 open for other environments
    /// they serve, with those environments.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub open_ports: BTreeMap<String, Vec<String>>,
}

/// What a node's plan says about the tunnel of an environment it serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct NodeTunnel {
    pub token: String,
    pub image: String,
    /// The tunnel the token this node holds belongs to.
    pub id: String,
    /// The number of connectors this node plans to run.
    #[serde(
        default = "default_tunnel_replicas",
        skip_serializing_if = "is_default_tunnel_replicas",
        deserialize_with = "deserialize_tunnel_replicas"
    )]
    #[schemars(range(min = 1, max = 25))]
    pub replicas: u16,
    /// The other environments on the node that keep ports 80 and 443 open.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_ports_for: Vec<String>,
}

impl SealedTunnel {
    pub fn validate(&self) -> Result<(), String> {
        let named = |value: &str, extra: &[u8]| {
            !value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || extra.contains(&byte))
        };
        let image = !self.image.is_empty()
            && self.image.len() <= 512
            && !self
                .image
                .chars()
                .any(|character| character.is_whitespace() || character.is_control());
        if named(&self.token, b".-_") && named(&self.id, b"-") && image {
            Ok(())
        } else {
            Err(format!(
                "the tunnel of the plan names secret '{}', tunnel '{}', and image '{}', which mm does not run",
                self.token, self.id, self.image
            ))
        }
    }
}

/// What an ingress node keeps of an environment's tunnel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct TableTunnel {
    pub token: String,
    pub image: String,
    /// The number of connectors this node runs.
    #[serde(
        default = "default_tunnel_replicas",
        skip_serializing_if = "is_default_tunnel_replicas",
        deserialize_with = "deserialize_tunnel_replicas"
    )]
    pub replicas: u16,
    /// The first connector's metrics port on the loopback address. Other
    /// replicas use the consecutive ports after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics_port: Option<u16>,
    /// Counts the tokens the node was given; a new one restarts the
    /// connector.
    #[serde(default)]
    pub generation: u64,
}

/// What an ingress node says about the connector of an environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub struct TunnelStatus {
    /// The secret that holds the tunnel's token.
    pub token: String,
    /// The number of connectors expected on this node.
    #[serde(
        default = "default_tunnel_replicas",
        skip_serializing_if = "is_default_tunnel_replicas"
    )]
    pub replicas: u16,
    /// How many connectors have a connection to Cloudflare, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connected_replicas: Option<u16>,
    /// The total connections to Cloudflare; `None` when no connector answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connections: Option<u32>,
    /// Whether the node's proxy has ports 80 or 443 open on its public
    /// addresses.
    #[serde(default)]
    pub public_ports: bool,
}

/// The hosts a connector sends to its node's proxy.
#[must_use]
pub fn tunnel_hosts(routes: &[IngressRoute]) -> Vec<String> {
    routes
        .iter()
        .map(|route| route.host.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The connector's configuration: each host to the node's proxy, and 404
/// for anything else.
pub fn connector_config(routes: &[IngressRoute]) -> Result<String, String> {
    #[derive(Serialize)]
    struct Config {
        ingress: Vec<Rule>,
    }
    #[derive(Serialize)]
    struct Rule {
        #[serde(skip_serializing_if = "Option::is_none")]
        hostname: Option<String>,
        service: String,
    }
    let proxy = format!("http://127.0.0.1:{TUNNEL_PORT}");
    let mut ingress = tunnel_hosts(routes)
        .into_iter()
        .map(|host| Rule {
            hostname: Some(host),
            service: proxy.clone(),
        })
        .collect::<Vec<_>>();
    ingress.push(Rule {
        hostname: None,
        service: "http_status:404".to_owned(),
    });
    serde_yaml_ng::to_string(&Config { ingress })
        .map_err(|error| format!("cannot write the tunnel connector's configuration: {error}"))
}

/// The Compose service of an environment's connector.
#[must_use]
pub fn connector_service(table: &str) -> String {
    format!("tunnel-{}", &blake3::hash(table.as_bytes()).to_hex()[..12])
}

/// The metrics port for `table`: the one it has, else the lowest one no
/// other table holds.
#[must_use]
pub fn metrics_port(
    table: &str,
    previous: Option<&IngressTable>,
    tables: &[(String, IngressTable)],
    ports: RangeInclusive<u16>,
) -> Option<u16> {
    super::allocate_connector_ports(table, previous, tables, ports, 1)
}

/// The tunnel a token belongs to: a Cloudflare Tunnel token is base64 of a
/// JSON object whose `t` is the tunnel's ID.
pub fn token_tunnel(decoded: &[u8]) -> Result<String, String> {
    #[derive(Deserialize)]
    struct Token {
        a: String,
        t: String,
        s: String,
    }
    let token: Token = serde_json::from_slice(decoded)
        .map_err(|_| "it is not a Cloudflare Tunnel token".to_owned())?;
    let named = |value: &str| {
        !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    if named(&token.a) && named(&token.t) && !token.s.is_empty() {
        Ok(token.t)
    } else {
        Err("it is not a Cloudflare Tunnel token".to_owned())
    }
}

/// What `mm doctor` finds about each node's connector of the environment.
#[must_use]
pub fn tunnel_diagnostics(nodes: &[crate::domain::workspace::NodeStatus]) -> Vec<Diagnostic> {
    let mut found = Vec::new();
    for node in nodes {
        let Some(tunnel) = &node.tunnel else {
            continue;
        };
        let problem = match tunnel.connected_replicas {
            Some(connected) if connected < tunnel.replicas => Some(format!(
                "{connected} of {} Cloudflare Tunnel connectors on node '{}' are connected to Cloudflare",
                tunnel.replicas, node.name
            )),
            None if tunnel.connections.unwrap_or_default() == 0 => Some(format!(
                "the Cloudflare Tunnel connector on node '{}' holds no connection to Cloudflare{}",
                node.name,
                if tunnel.connections.is_none() {
                    " and does not answer"
                } else {
                    ""
                }
            )),
            _ => None,
        };
        if let Some(problem) = problem {
            found.push(
                Diagnostic::error("MM_TUNNEL_NOT_CONNECTED", problem)
                .with_help(format!(
                    "`docker logs` or `podman logs` of the connector's container (mm-ingress-tunnel-…) on '{}' says why; a token that Cloudflare refuses is stored again with `mm secret set {} --stdin`, and the next deployment restarts the connector",
                    node.name, tunnel.token
                )),
            );
        }
        if tunnel.public_ports {
            found.push(
                Diagnostic::warning(
                    "MM_TUNNEL_PUBLIC_PORTS",
                    format!(
                        "node '{}' keeps ports 80 and 443 open for an environment with public ingress; this environment's routes are not served on them",
                        node.name
                    ),
                )
                .with_help(
                    "give that environment `ingress.type: cloudflared`, or move its ingress to other nodes with `cluster.ingress`, to close them",
                ),
            );
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn single_connector_keeps_the_old_plan_shape() -> Result<(), serde_json::Error> {
        let legacy = json!({"token": "secret", "image": "cloudflared", "id": "tunnel"});
        let node: NodeTunnel = serde_json::from_value(legacy.clone())?;
        let sealed: SealedTunnel = serde_json::from_value(legacy.clone())?;
        assert_eq!(node.replicas, 1);
        assert_eq!(sealed.replicas, 1);
        assert_eq!(serde_json::to_value(node)?, legacy);
        assert_eq!(serde_json::to_value(sealed)?, legacy);

        let replicated =
            json!({"token": "secret", "image": "cloudflared", "id": "tunnel", "replicas": 2});
        let sealed: SealedTunnel = serde_json::from_value(replicated.clone())?;
        assert_eq!(sealed.replicas, 2);
        assert_eq!(serde_json::to_value(sealed)?, replicated);
        Ok(())
    }

    #[test]
    fn tunnel_replica_limit_counts_all_ingress_nodes() {
        assert!(validate_tunnel_replicas(0, 1).is_err());
        assert!(validate_tunnel_replicas(26, 1).is_err());
        assert!(validate_tunnel_replicas(5, 5).is_ok());
        assert!(validate_tunnel_replicas(5, 6).is_err());
        assert!(validate_tunnel_replicas(1, 26).is_err());
    }
}
