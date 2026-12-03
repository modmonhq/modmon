// The trees of commits a host no longer needs: removed after each
// deployment, and when the daemon starts.

impl RemoteDaemon {
    /// Removes the commit trees no environment on this host needs.
    pub async fn prune_commit_trees(&self) {
        match self.access.enrolled_environments() {
            Ok(enrolled) => self.prune_environments(&enrolled).await,
            Err(error) => tracing::warn!(%error, "commit trees are not pruned"),
        }
    }

    async fn prune_after_deployment(&self, project: crate::domain::workspace::ProjectId, environment: &str) {
        self.prune_environments(&[(project, environment.to_owned())]).await;
    }

    async fn prune_environments(&self, environments: &[(crate::domain::workspace::ProjectId, String)]) {
        let keep = match self.access.load_host() {
            Ok((host, _)) => host.keep_commits.unwrap_or(crate::domain::host_disk::DEFAULT_KEEP_COMMITS),
            Err(error) => {
                tracing::warn!(%error, "commit trees are not pruned");
                return;
            }
        };
        let mut removed = Vec::new();
        let mut candidates = Vec::new();
        for (project, environment) in environments {
            removed.extend(self.repositories.leftover_trees(*project, environment));
            let needed = match self.needed_commits(*project, environment) {
                Ok(needed) => needed,
                Err(error) => {
                    tracing::warn!(%environment, %error, "the commit trees of an environment are not pruned");
                    continue;
                }
            };
            let names = self.repositories.tree_names(*project, environment);
            let surplus = crate::domain::host_disk::trees_to_remove(&names, &needed, keep as usize);
            candidates.extend(surplus.into_iter().map(|name| (*project, environment.as_str(), name)));
        }
        if !candidates.is_empty() {
            removed.extend(self.retire_unused(&candidates).await);
        }
        if !removed.is_empty() {
            tokio::task::spawn_blocking(move || crate::adapters::remote::remove_trees(&removed));
        }
    }

    /// Moves aside each candidate tree no container uses; nothing when the
    /// engines cannot say which are in use.
    async fn retire_unused(
        &self,
        candidates: &[(crate::domain::workspace::ProjectId, &str, String)],
    ) -> Vec<std::path::PathBuf> {
        let Some(in_use) = self.use_cases.paths_in_use(&self.config.projects_root).await else {
            tracing::warn!("commit trees are kept: the container engine did not say which ones its containers use");
            return Vec::new();
        };
        let fresh = Duration::from_millis(u64::try_from(PLAN_TTL_MS).unwrap_or_default());
        let mut retired = Vec::new();
        for (project, environment, name) in candidates {
            let tree = self.repositories.checkout_path(*project, environment, name);
            if in_use.iter().any(|path| path.starts_with(&tree)) {
                continue;
            }
            match self.repositories.retire_tree(*project, environment, name, fresh) {
                Ok(Some(aside)) => retired.push(aside),
                Ok(None) => {}
                Err(error) => tracing::warn!(%environment, tree = %name, %error, "a commit tree is kept"),
            }
        }
        retired
    }

    /// The commits whose trees an environment needs: the one it runs, the
    /// one a rollback returns to, a rollout's, and those of recent plans.
    fn needed_commits(
        &self,
        project: crate::domain::workspace::ProjectId,
        environment: &str,
    ) -> Result<std::collections::BTreeSet<String>, MmError> {
        let mut needed = std::collections::BTreeSet::new();
        if let Some(deployed) = self.access.deployed(project, environment)? {
            needed.insert(deployed.commit);
        }
        let stored = self.access.deployments(project, environment)?;
        needed.extend(stored.current.into_iter().chain(stored.previous).map(|record| record.commit));
        if let Some(rollout) = stored.rollout {
            needed.extend(rollout.interrupted.map(|interrupted| interrupted.commit));
            needed.insert(rollout.commit);
        }
        let within = Duration::from_millis(u64::try_from(PLAN_TTL_MS).unwrap_or_default());
        needed.extend(self.journal.planned_commits(project, environment, within));
        Ok(needed)
    }
}

impl RemoteDaemon {
    /// The filesystems of the host's root, mm's state and commit trees,
    /// and the engines' images, each once.
    async fn disk_space(&self) -> Vec<crate::domain::host_disk::DiskSpace> {
        let paths = [
            std::path::PathBuf::from("/"),
            self.config.state_root.clone(),
            self.config.projects_root.clone(),
            std::path::PathBuf::from("/var/lib/docker"),
            std::path::PathBuf::from("/var/lib/containers/storage"),
        ];
        let measured = tokio::task::spawn_blocking(move || measure_disks(&paths));
        match tokio::time::timeout(Duration::from_secs(2), measured).await {
            Ok(Ok(disks)) => disks,
            _ => Vec::new(),
        }
    }
}

fn measure_disks(paths: &[std::path::PathBuf]) -> Vec<crate::domain::host_disk::DiskSpace> {
    let mut found: Vec<(u64, crate::domain::host_disk::DiskSpace)> = Vec::new();
    for path in paths {
        let Ok(stat) = rustix::fs::statvfs(path) else {
            continue;
        };
        let shown = path.display().to_string();
        if let Some((_, disk)) = found.iter_mut().find(|(id, _)| *id == stat.f_fsid) {
            disk.paths.push(shown);
            continue;
        }
        found.push((stat.f_fsid, crate::domain::host_disk::DiskSpace {
            paths: vec![shown],
            total_bytes: stat.f_blocks.saturating_mul(stat.f_frsize),
            available_bytes: stat.f_bavail.saturating_mul(stat.f_frsize),
        }));
    }
    found.into_iter().map(|(_, disk)| disk).collect()
}
