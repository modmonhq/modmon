use super::*;
use mm::domain::scheduler::{ReconciliationAction, ReconciliationPlan};

fn rewrite(setup: &Setup, from: &str, to: &str) -> Result<(), Box<dyn std::error::Error>> {
    let path = setup.selection.start.join(".config/mm.yaml");
    let source = fs::read_to_string(&path)?;
    assert!(source.contains(from), "the fixture has no {from:?}");
    fs::write(&path, source.replacen(from, to, 1))?;
    Ok(())
}

fn created(plan: &ReconciliationPlan, action: ReconciliationAction) -> Vec<&str> {
    plan.changes
        .iter()
        .filter(|change| change.action == action)
        .map(|change| change.name.as_str())
        .collect()
}

fn in_environment(setup: &Setup, environment: &str) -> WorkspaceSelection {
    WorkspaceSelection::new(&setup.selection.start, Some(environment.to_owned()))
}

const NIGHTLY: &str = "schedules:\n  nightly:\n    job: production-only\n    cron: \"0 3 * * *\"\n";

#[test]
fn a_job_that_leaves_out_the_environment_drops_its_schedules_there()
-> Result<(), Box<dyn std::error::Error>> {
    let setup = setup(true)?;
    rewrite(&setup, "schedules:\n", NIGHTLY)?;
    let local = setup
        .service
        .plan_reconciliation(&setup.selection, &approval())?;
    assert_eq!(created(&local, ReconciliationAction::CreateJob), ["task"]);
    assert_eq!(
        created(&local, ReconciliationAction::CreateSchedule),
        ["every-minute"]
    );
    let production = setup
        .service
        .plan_reconciliation(&in_environment(&setup, "production"), &approval())?;
    assert_eq!(
        created(&production, ReconciliationAction::CreateSchedule),
        ["every-minute", "nightly"]
    );

    rewrite(&setup, "job: production-only", "job: absent")?;
    let unknown = setup
        .service
        .plan_reconciliation(&setup.selection, &approval())
        .err()
        .ok_or("a schedule of an unknown job was planned")?;
    assert!(
        unknown
            .to_string()
            .contains("schedule 'nightly' references unknown job 'absent'"),
        "{unknown}"
    );
    Ok(())
}

#[test]
fn a_schedule_runs_only_in_the_environments_it_names() -> Result<(), Box<dyn std::error::Error>> {
    let setup = setup(true)?;
    rewrite(
        &setup,
        "    job: task\n",
        "    job: task\n    environments: [production]\n",
    )?;
    let local = setup
        .service
        .plan_reconciliation(&setup.selection, &approval())?;
    assert_eq!(created(&local, ReconciliationAction::CreateJob), ["task"]);
    assert!(created(&local, ReconciliationAction::CreateSchedule).is_empty());
    let production = setup
        .service
        .plan_reconciliation(&in_environment(&setup, "production"), &approval())?;
    assert_eq!(
        created(&production, ReconciliationAction::CreateSchedule),
        ["every-minute"]
    );

    let refused = setup
        .service
        .run_schedule_now(&setup.selection, "every-minute", &approval())
        .err()
        .ok_or("a schedule ran in an environment it leaves out")?;
    assert!(
        refused
            .to_string()
            .contains("schedules.every-minute.environments leaves it out"),
        "{refused}"
    );
    Ok(())
}

#[test]
fn schedule_environments_are_checked_against_the_job() -> Result<(), Box<dyn std::error::Error>> {
    let setup = setup(true)?;
    rewrite(
        &setup,
        "schedules:\n",
        &format!("{NIGHTLY}    environments: [local, staging]\n"),
    )?;
    let document = ConfigLoader.load_from(&setup.selection.start)?;
    let findings = mm::adapters::config::validate(&document, "production")
        .diagnostics
        .into_iter()
        .filter(|diagnostic| diagnostic.code.starts_with("MM_SCHEDULE_ENVIRONMENT"))
        .map(|diagnostic| (diagnostic.code, diagnostic.message))
        .collect::<Vec<_>>();
    assert_eq!(
        findings,
        [
            (
                "MM_SCHEDULE_ENVIRONMENT_INVALID".to_owned(),
                "schedules.nightly.environments names 'local', where job 'production-only' does not run; add it to jobs.production-only.environments or remove it from schedules.nightly.environments".to_owned()
            ),
            (
                "MM_SCHEDULE_ENVIRONMENT_UNKNOWN".to_owned(),
                "schedules.nightly.environments references unknown environment 'staging'"
                    .to_owned()
            ),
        ]
    );
    Ok(())
}

#[test]
fn local_overrides_cannot_move_a_schedule_between_environments()
-> Result<(), Box<dyn std::error::Error>> {
    let setup = setup(true)?;
    fs::write(
        setup.selection.start.join(".config/mm.overrides.yaml"),
        "schedules:\n  every-minute:\n    environments: [local]\n",
    )?;
    let refused = ConfigLoader
        .load_from(&setup.selection.start)
        .err()
        .ok_or("an override set a schedule's environments")?;
    assert!(
        refused
            .to_string()
            .contains("cannot set 'schedules.every-minute.environments'"),
        "{refused}"
    );
    Ok(())
}
