//! Pausing and resuming a schedule by hand, on this machine or on the host
//! that keeps it.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::ScheduleRecord;

/// Pauses (`enabled: false`) or resumes one schedule a deployment
/// reconciled on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScheduleToggle {
    pub schedule: String,
    pub enabled: bool,
}

/// Who paused or resumed a schedule by hand, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScheduleOverride {
    pub principal: String,
    pub at_unix_ms: i64,
}

/// The pause or resume by hand still in force: the newest one, while the
/// schedule is not what its definition says.
#[must_use]
pub fn schedule_override(
    enabled: bool,
    defined_enabled: bool,
    newest: Option<ScheduleOverride>,
) -> Option<ScheduleOverride> {
    newest.filter(|_| enabled != defined_enabled)
}

/// The schedules every node keeps, as one list by name and node. A
/// schedule that no node keeps any more is listed once, retired.
#[must_use]
pub fn merge_node_schedules(mut records: Vec<ScheduleRecord>) -> Vec<ScheduleRecord> {
    records.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then_with(|| left.retired.cmp(&right.retired))
            .then_with(|| left.node.cmp(&right.node))
    });
    let kept = records
        .iter()
        .filter(|record| !record.retired)
        .map(|record| record.name.clone())
        .collect::<BTreeSet<_>>();
    let mut retired = BTreeSet::new();
    records.retain(|record| {
        !record.retired || (!kept.contains(&record.name) && retired.insert(record.name.clone()))
    });
    records
}

/// Why `schedule` cannot be paused or resumed: no host of `environment`
/// keeps it.
#[must_use]
pub fn schedule_not_kept(environment: &str, schedule: &str) -> crate::domain::error::MmError {
    crate::domain::error::MmError::Environment {
        message: format!(
            "no host of '{environment}' keeps schedule '{schedule}': it is not in the deployed configuration, or its job does not run in '{environment}'. `mm job schedule list --environment {environment}` lists the schedules its hosts keep"
        ),
    }
}
