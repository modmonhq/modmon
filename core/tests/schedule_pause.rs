//! A schedule paused or resumed by hand stays so through a deployment that
//! leaves its definition alone, and follows its definition again once a
//! deployment changes it. The schedules list says who paused it and when.

use std::collections::BTreeMap;

use mm::adapters::state::SqliteStateStore;
use mm::app::ports::SchedulerRepository;
use mm::domain::config::ScheduleConfig;
use mm::domain::scheduler::{
    DesiredDefinitions, JobAuditRecord, ReconciliationCommit, ScheduleOverride, ScheduleRecord,
    merge_node_schedules, reconciliation_plan,
};
use mm::domain::workspace::ProjectId;
use uuid::Uuid;

mod temp_dirs;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const START: i64 = 1_796_000_000_000;

fn project() -> ProjectId {
    ProjectId(Uuid::from_u128(0x98))
}

fn desired(cron: &str, enabled: bool) -> TestResult<DesiredDefinitions> {
    let job = serde_json::from_value(serde_json::json!({
        "module": "app", "service": "web", "command": ["backup"],
    }))?;
    let schedule: ScheduleConfig = serde_json::from_value(serde_json::json!({
        "job": "backup", "cron": cron, "enabled": enabled,
    }))?;
    Ok(DesiredDefinitions {
        jobs: BTreeMap::from([("backup".to_owned(), job)]),
        schedules: BTreeMap::from([("nightly".to_owned(), schedule)]),
    })
}

fn deploy(store: &SqliteStateStore, desired: &DesiredDefinitions, at: i64) -> TestResult {
    let stored = store.definition_hashes(project(), "production")?;
    let plan = reconciliation_plan(
        project(),
        "production".to_owned(),
        format!("{:064x}", at),
        desired,
        &stored,
    )?;
    store.reconcile(&ReconciliationCommit {
        plan,
        desired: desired.clone(),
        now_unix_ms: at,
        principal: "deployment".to_owned(),
        source: "deployment".to_owned(),
    })?;
    Ok(())
}

fn toggle(
    store: &SqliteStateStore,
    by: &str,
    enabled: bool,
    at: i64,
) -> TestResult<ScheduleRecord> {
    let audit = JobAuditRecord {
        occurred_at_unix_ms: at,
        project_id: project(),
        environment: "production".to_owned(),
        principal: by.to_owned(),
        source: "authenticated-ssh-relay".to_owned(),
        action: if enabled { "enable" } else { "disable" }.to_owned(),
        subject_kind: "schedule".to_owned(),
        subject_id: "nightly".to_owned(),
        definition_hash: None,
        details: BTreeMap::new(),
    };
    let next = enabled.then_some(at + 60_000);
    Ok(store.set_schedule_enabled(project(), "production", "nightly", enabled, next, &audit)?)
}

fn nightly(store: &SqliteStateStore) -> TestResult<ScheduleRecord> {
    store
        .list_schedules(project(), "production")?
        .into_iter()
        .find(|schedule| schedule.name == "nightly")
        .ok_or_else(|| "schedule nightly is not listed".into())
}

#[test]
fn a_pause_outlives_a_deployment_that_keeps_the_definition_and_ends_with_one_that_changes_it()
-> TestResult {
    let temporary = temp_dirs::tempdir()?;
    let store = SqliteStateStore::open(&temporary.path().join("state.sqlite3"))?;
    deploy(&store, &desired("0 2 * * *", true)?, START)?;
    assert_eq!(nightly(&store)?.by_hand, None);

    let paused = toggle(&store, "bob", false, START + 1_000)?;
    let by_bob = Some(ScheduleOverride {
        principal: "bob".to_owned(),
        at_unix_ms: START + 1_000,
    });
    assert_eq!((paused.enabled, &paused.by_hand), (false, &by_bob));

    deploy(&store, &desired("0 2 * * *", true)?, START + 2_000)?;
    let kept = nightly(&store)?;
    assert!(
        !kept.enabled,
        "a deployment that keeps the definition resumed the schedule"
    );
    assert_eq!(kept.next_due_at_unix_ms, None);
    assert_eq!(kept.by_hand, by_bob);

    deploy(&store, &desired("0 3 * * *", true)?, START + 3_000)?;
    let changed = nightly(&store)?;
    assert!(changed.enabled);
    assert!(changed.next_due_at_unix_ms.is_some());
    assert_eq!(changed.by_hand, None);
    Ok(())
}

#[test]
fn a_schedule_resumed_against_its_definition_says_so_until_it_is_set_back() -> TestResult {
    let temporary = temp_dirs::tempdir()?;
    let store = SqliteStateStore::open(&temporary.path().join("state.sqlite3"))?;
    deploy(&store, &desired("0 2 * * *", false)?, START)?;
    let resumed = toggle(&store, "carol", true, START + 1_000)?;
    assert!(resumed.enabled);
    assert_eq!(
        resumed.by_hand.map(|by| by.principal).as_deref(),
        Some("carol")
    );
    deploy(&store, &desired("0 2 * * *", false)?, START + 2_000)?;
    assert!(nightly(&store)?.enabled);
    let back = toggle(&store, "carol", false, START + 3_000)?;
    assert_eq!((back.enabled, back.by_hand), (false, None));
    Ok(())
}

fn record(name: &str, node: &str, retired: bool) -> ScheduleRecord {
    ScheduleRecord {
        name: name.to_owned(),
        project_id: project(),
        environment: "production".to_owned(),
        job: "backup".to_owned(),
        enabled: true,
        retired,
        next_due_at_unix_ms: None,
        definition_hash: "a".repeat(64),
        generation: 1,
        by_hand: None,
        node: Some(node.to_owned()),
    }
}

#[test]
fn the_nodes_schedules_list_each_kept_schedule_and_a_retired_one_once() {
    let merged = merge_node_schedules(vec![
        record("nightly", "app-2", false),
        record("nightly", "app-1", true),
        record("weekly", "app-2", true),
        record("weekly", "app-1", true),
        record("hourly", "app-3", false),
        record("hourly", "app-1", false),
    ]);
    let listed = merged
        .iter()
        .map(|schedule| {
            (
                schedule.name.as_str(),
                schedule.node.as_deref().unwrap_or_default(),
                schedule.retired,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        listed,
        [
            ("hourly", "app-1", false),
            ("hourly", "app-3", false),
            ("nightly", "app-2", false),
            ("weekly", "app-1", true),
        ]
    );
}
