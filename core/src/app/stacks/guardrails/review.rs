//! What `mm config validate --for-remote` reports: the guardrail findings
//! of each environment a remote host plans, refused or allowed.

use std::path::Path;

use crate::domain::config::ConfigDocument;
use crate::domain::diagnostic::Diagnostic;
use crate::domain::error::MmError;
use crate::domain::host_policy::{EnrolledProject, HostPolicy};

/// The findings of `requested`, or without it of every environment a host
/// policy applies to: the ones `policy` runs for the project, or without a
/// policy every environment whose target is not `local`. With `policy`,
/// what its `allow` list grants is reported as allowed.
pub fn remote_guardrail_diagnostics(
    document: &ConfigDocument,
    requested: Option<&str>,
    policy: Option<(&Path, &HostPolicy)>,
) -> Result<Vec<Diagnostic>, MmError> {
    let enrolled = policy
        .map(|(path, policy)| {
            enrolled_project(document, path, policy).map(|project| (path, project))
        })
        .transpose()?;
    let environments = match (requested, &enrolled) {
        (Some(environment), _) => vec![environment.to_owned()],
        (None, Some((_, project))) => project
            .environments
            .iter()
            .filter(|environment| document.config.environments.contains_key(*environment))
            .cloned()
            .collect(),
        (None, None) => remote_environments(document),
    };
    let mut diagnostics = Vec::new();
    for environment in &environments {
        for finding in super::project_findings(document, environment)? {
            diagnostics.push(match &enrolled {
                Some((path, project)) if super::allows(&project.allow, &finding) => {
                    Diagnostic::info(
                        "MM_REMOTE_GUARDRAIL_ALLOWED",
                        format!(
                            "the host policy allows this in environment '{environment}': {finding}"
                        ),
                    )
                    .at_path(*path)
                }
                _ if finding.resource_name.is_some() => Diagnostic::warning(
                    "MM_REMOTE_GUARDRAIL_NAME",
                    format!(
                        "a remote host may refuse this in environment '{environment}': {finding}"
                    ),
                )
                .at_path(document.source("stacks"))
                .with_help(format!(
                    "a host runs it only when the name is the stack's Compose project name on that host or starts with it and `_`, or when the host admin allows {} for {}. Leaving `name:` out makes Compose create a new, empty one, so keep it until any data is moved",
                    finding.feature, finding.subject
                )),
                _ if finding.feature == super::namespaces::CONTAINER_JOIN => {
                    refused(document, environment, &finding).with_help(
                        "no host exception allows this: write the mode itself, and `service:<service>` to join a service of the same stack",
                    )
                }
                _ if !finding.grantable() => refused(document, environment, &finding)
                    .with_help("no host exception allows this: change the mount as the message says"),
                Some((path, _)) => refused(document, environment, &finding).with_help(format!(
                    "drop the feature, or allow it for {} under this project's `allow` in {}{}",
                    finding.subject,
                    path.display(),
                    finding.host_path.as_ref().map_or(String::new(), |host_path| format!(
                        ", with `{}` under its `paths`",
                        host_path.display()
                    ))
                )),
                None => refused(document, environment, &finding).with_help(
                    "drop the feature, or ask the host admin to allow it for this service in host.yaml",
                ),
            });
        }
        if let Some((path, policy)) = policy {
            diagnostics.extend(crate::app::config_validation::location_diagnostics(
                document,
                environment,
                path,
                policy,
            ));
        }
    }
    Ok(diagnostics)
}

/// The environments whose target, their own or the project's, is a remote
/// host or cluster rather than `local`.
fn remote_environments(document: &ConfigDocument) -> Vec<String> {
    document
        .config
        .environments
        .keys()
        .filter(|environment| !on_local_target(document, environment))
        .cloned()
        .collect()
}

/// Whether `environment`'s target, its own or the project's, is `local`:
/// this machine, as far as a check without the machine's targets can tell.
pub(in crate::app::stacks) fn on_local_target(
    document: &ConfigDocument,
    environment: &str,
) -> bool {
    document.config.on_local_target(environment)
}

fn refused(
    document: &ConfigDocument,
    environment: &str,
    finding: &super::GuardrailFinding,
) -> Diagnostic {
    Diagnostic::error(
        "MM_REMOTE_GUARDRAIL",
        format!("a remote host refuses this in environment '{environment}': {finding}"),
    )
    .at_path(document.source("stacks"))
}

fn enrolled_project<'a>(
    document: &ConfigDocument,
    path: &Path,
    policy: &'a HostPolicy,
) -> Result<&'a EnrolledProject, MmError> {
    let id = document.config.project.id;
    policy
        .projects
        .get(&id)
        .ok_or_else(|| MmError::ConfigParse {
            path: path.to_path_buf(),
            message: format!(
                "the host policy enrolls no project {} (`project.id` in .config/mm.yaml), so its hosts refuse every request for this project; pass the policy of a host this project deploys to",
                id.0
            ),
        })
}
