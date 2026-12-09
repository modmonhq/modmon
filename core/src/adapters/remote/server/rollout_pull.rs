// Pulling a rollout's images on a host, either all stacks up front or one
// `after:` layer at a time.

impl RemoteDaemon {
    /// Pulls the images this host's part of plan `hash` runs — every stack
    /// when `stacks` is `None` (`RolloutStep::Pull`), or only `stacks` when
    /// `Some` (`RolloutStep::PullStacks`). Works both before `Begin`
    /// (`RolloutState::Held`) and after `Begin` (`RolloutState::Running`),
    /// and changes no containers.
    async fn pull_rollout(
        &self,
        context: &RemoteRequestContext,
        hash: &str,
        stacks: Option<&[String]>,
        timeout: Duration,
        pass: &MutationPass,
    ) -> Result<crate::domain::rollout::RolloutAnswer, MmError> {
        let held = self.holder(context, hash)?;
        let scope = &context.scope;
        let section = match held.state {
            RolloutState::Running => self.rollout_section(scope, hash)?,
            _ => {
                let node_hash = self.sealed_section(scope, hash)?.unwrap_or_else(|| hash.to_owned());
                let reviewed_at = held.reviewed_at(now_unix_ms()?);
                let StoredRemotePlan::Deployment(remote) = self.journal.read_plan(&node_hash, scope, reviewed_at)? else {
                    return Err(MmError::Security {
                        message: format!("plan {hash} is not a deployment plan"),
                    });
                };
                RolloutSection::of(self, *remote)
            }
        };
        let Some(plan) = &section.plan else {
            if stacks.is_some_and(|requested| !requested.is_empty()) {
                return Err(MmError::State {
                    message: format!("plan {hash} places nothing on this host, so it has no stacks here"),
                });
            }
            return Ok(crate::domain::rollout::RolloutAnswer::Pulled);
        };
        let budget = i64::try_from(timeout.as_millis()).unwrap_or(i64::MAX);
        self.note_rollout(context, hash, |rollout, now| {
            rollout.expires_at_unix_ms = now.saturating_add(budget).saturating_add(LOCK_LEASE_MS);
        })?;
        let rolling = section.context(context);
        let pulling = self.use_cases.pull_planned(&rolling, plan, stacks);
        let pulled = self.watched(context, pass, timeout, pulling).await;
        if let Err(error @ MmError::Security { .. }) = pulled {
            return Err(self.lease_ends(context, hash, error));
        }
        let nobody = nobody_renews(pass);
        self.note_rollout(context, hash, |rollout, now| {
            rollout.expires_at_unix_ms = if nobody { now } else { now.saturating_add(LOCK_LEASE_MS) };
        })?;
        let step_name = if stacks.is_some() { "pull_stacks" } else { "pull" };
        pulled.map_err(|error| host_failure(context, step_name, error))?;
        Ok(crate::domain::rollout::RolloutAnswer::Pulled)
    }
}
