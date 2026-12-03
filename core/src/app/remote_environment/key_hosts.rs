//! What `mm key upgrade` needs of each host: which `mmd` and OpenSSH it
//! runs, and which device key it saw sign in.

use futures_util::future::join_all;

use super::{RemoteEnvironment, RemoteNode};
use crate::domain::key::KeyHost;

impl RemoteEnvironment {
    /// Every host of the environment as it answered. Never fails; a host
    /// that does not answer says why.
    pub async fn key_hosts(&self, environment: &str) -> Vec<KeyHost> {
        let fix = crate::domain::update_steps::upgrade_commands(environment, self.is_cluster())
            .0
            .into_iter()
            .next();
        join_all(
            self.nodes
                .iter()
                .map(|node| self.key_host(node, environment, fix.clone())),
        )
        .await
    }

    async fn key_host(&self, node: &RemoteNode, environment: &str, fix: Option<String>) -> KeyHost {
        let mut host = KeyHost {
            environment: environment.to_owned(),
            target: self.target.clone(),
            node: self.name_of(node).to_owned(),
            cluster: self.is_cluster(),
            mmd_version: None,
            openssh: None,
            signed_in_with: None,
            problem: None,
            fix,
        };
        let transport = match &node.transport {
            Ok(transport) => transport,
            Err(unavailable) => {
                host.problem = Some(format!("{}. {}", unavailable.problem, unavailable.help));
                return host;
            }
        };
        match transport.node(node.scope.clone()).await {
            Ok(facts) => {
                host.mmd_version = Some(facts.daemon_version);
                host.openssh = facts.openssh;
            }
            Err(error) => {
                host.problem = Some(error.to_string());
                return host;
            }
        }
        match transport.whoami(node.scope.clone()).await {
            Ok(identity) => host.signed_in_with = Some(identity.key_fingerprint),
            Err(error) => host.problem = Some(error.to_string()),
        }
        host
    }
}
