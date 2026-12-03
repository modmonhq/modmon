//! The hosts `mm key upgrade` checks: every host of the project's remote
//! environments, reached with this device's key.

use super::*;

use crate::app::KeyUpgradeService;
use crate::app::ports::KeyReachSource;
use crate::domain::key::KeyReach;

/// The review and apply of `mm key upgrade`, for the project at `start`.
pub(crate) fn key_upgrade_service(
    start: PathBuf,
    home: Option<PathBuf>,
) -> Result<KeyUpgradeService, MmError> {
    let keys = super::key_service(home.as_deref())?;
    Ok(KeyUpgradeService::new(
        keys,
        Arc::new(ProjectKeyReach { start, home }),
    ))
}

struct ProjectKeyReach {
    start: PathBuf,
    home: Option<PathBuf>,
}

#[async_trait::async_trait]
impl KeyReachSource for ProjectKeyReach {
    async fn reach(&self) -> KeyReach {
        let Ok(document) = ConfigLoader.load_from(&self.start) else {
            return KeyReach::default();
        };
        let listed = document
            .config
            .users
            .values()
            .flat_map(|user| &user.keys)
            .filter_map(|key| crate::domain::host_policy::parse_public_key(key.line()).ok())
            .map(|key| key.fingerprint)
            .collect();
        let names = document
            .config
            .environments
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let found =
            futures_util::future::join_all(names.iter().map(|name| self.environment(name))).await;
        let mut reach = KeyReach {
            in_project: true,
            listed,
            ..KeyReach::default()
        };
        for environment in found {
            match environment {
                Ok(hosts) => reach.hosts.extend(hosts),
                Err(problem) => reach.problems.push(problem),
            }
        }
        reach
    }
}

impl ProjectKeyReach {
    async fn environment(&self, name: &str) -> Result<Vec<crate::domain::key::KeyHost>, String> {
        let selection = WorkspaceSelection::new(&self.start, Some(name.to_owned()));
        let home = self.home.as_deref();
        let remote = resolve_runtime(&self.start, home, None, None, Some(name), false, true)
            .and_then(|runtime| remote_environment(&selection, home, runtime));
        match remote {
            Ok(Some(environment)) => Ok(environment.key_hosts(name).await),
            Ok(None)
            | Err(MmError::Setup {
                issue: crate::domain::readiness::SetupIssue::MissingTarget { .. },
            }) => Ok(Vec::new()),
            Err(error) => Err(format!(
                "the hosts of environment '{name}' could not be listed: {error}"
            )),
        }
    }
}
