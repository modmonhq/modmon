//! The schedules of a remote environment: what each node keeps, and
//! pausing or resuming one on every node that keeps it.

use futures_util::future::join_all;

use super::{RemoteEnvironment, in_node, with_message};
use crate::domain::error::MmError;
use crate::domain::scheduler::{
    ScheduleRecord, ScheduleToggle, merge_node_schedules, schedule_not_kept,
};

impl RemoteEnvironment {
    /// The schedules every node keeps, each labelled with its node.
    pub async fn schedules(&self) -> Result<Vec<ScheduleRecord>, MmError> {
        let asked = self.nodes.iter().collect::<Vec<_>>();
        let answers = join_all(asked.iter().map(|node| async move {
            let mut schedules = node.connect()?.schedules(node.scope.clone()).await?;
            for schedule in &mut schedules {
                schedule.node.clone_from(&node.name);
            }
            Ok(schedules)
        }))
        .await;
        Ok(merge_node_schedules(
            self.all_or_explain(&asked, answers)?
                .into_iter()
                .flatten()
                .collect(),
        ))
    }

    /// Pauses or resumes `toggle.schedule` on every node that keeps it, one
    /// node at a time, and answers each node's schedule as it now is.
    pub async fn set_schedule(
        &self,
        toggle: &ScheduleToggle,
    ) -> Result<Vec<ScheduleRecord>, MmError> {
        let keeping = self
            .schedules()
            .await?
            .into_iter()
            .filter(|schedule| schedule.name == toggle.schedule && !schedule.retired)
            .map(|schedule| schedule.node)
            .collect::<Vec<_>>();
        if keeping.is_empty() {
            return Err(schedule_not_kept(
                &self.first().scope.environment,
                &toggle.schedule,
            ));
        }
        let mut changed = Vec::with_capacity(keeping.len());
        for name in keeping {
            let node = self
                .nodes
                .iter()
                .find(|node| node.name == name)
                .unwrap_or_else(|| self.first());
            let answer = match node.connect() {
                Ok(transport) => {
                    transport
                        .set_schedule(node.scope.clone(), toggle.clone())
                        .await
                }
                Err(error) => Err(error),
            };
            match answer {
                Ok(mut schedule) => {
                    schedule.node.clone_from(&node.name);
                    changed.push(schedule);
                }
                Err(error) => return Err(stopped(in_node(name.as_deref(), error), &changed)),
            }
        }
        Ok(changed)
    }
}

/// A change that stopped at one node, saying which nodes it changed before.
fn stopped(error: MmError, changed: &[ScheduleRecord]) -> MmError {
    let done = changed
        .iter()
        .filter_map(|schedule| schedule.node.as_deref())
        .collect::<Vec<_>>();
    if done.is_empty() {
        return error;
    }
    with_message(error, |message| {
        format!("{message}. Already changed on: {}", done.join(", "))
    })
}
