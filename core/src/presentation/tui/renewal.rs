//! What the TUI asks before it restarts or recreates a service.

use super::model::{Confirm, Model};
use super::ops::ServiceTarget;
use super::update::Action;

pub(super) fn restart_confirmation(model: &Model, target: ServiceTarget) -> Confirm {
    let scope = if target.container.is_some() {
        format!("Restarts the container {}.", target.label)
    } else {
        let containers = model
            .services()
            .iter()
            .find(|service| service.stack == target.stack && service.name == target.service)
            .map_or(0, |service| super::service_nodes::current(service).count());
        match containers {
            0 | 1 => format!("Restarts the container of {}.", target.service),
            count => format!("Restarts all {count} containers of {}.", target.service),
        }
    };
    Confirm {
        title: format!("Restart {}?", target.label),
        lines: vec![
            scope,
            "Requests in flight are dropped.".to_owned(),
            "The image, configuration, and volumes stay as deployed.".to_owned(),
        ],
        accept: "restart",
        destructive: true,
        action: Action::Restart(target),
    }
}

pub(super) fn recreate_confirmation(target: ServiceTarget) -> Confirm {
    Confirm {
        title: format!("Recreate {}?", target.label),
        lines: vec![
            format!(
                "Replaces every container of {} with a new one from the deployed configuration.",
                target.service
            ),
            "Requests in flight are dropped.".to_owned(),
            "Volumes are kept; nothing is deployed.".to_owned(),
        ],
        accept: "recreate",
        destructive: true,
        action: Action::Recreate(target),
    }
}
